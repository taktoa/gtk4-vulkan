use std::sync::Arc;
use std::thread;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4_vulkan::VulkanArea;
use smallvec::smallvec;
use vulkano::VulkanError;
use vulkano::buffer::Buffer;
use vulkano::buffer::BufferContents;
use vulkano::buffer::BufferCreateInfo;
use vulkano::buffer::BufferUsage;
use vulkano::command_buffer::AutoCommandBufferBuilder;
use vulkano::command_buffer::CommandBufferSubmitInfo;
use vulkano::command_buffer::CommandBufferUsage;
use vulkano::command_buffer::PrimaryAutoCommandBuffer;
use vulkano::command_buffer::RenderPassBeginInfo;
use vulkano::command_buffer::SubmitInfo;
use vulkano::command_buffer::SubpassBeginInfo;
use vulkano::command_buffer::allocator::StandardCommandBufferAllocator;
use vulkano::memory::allocator::AllocationCreateInfo;
use vulkano::memory::allocator::MemoryTypeFilter;
use vulkano::pipeline::DynamicState;
use vulkano::pipeline::GraphicsPipeline;
use vulkano::pipeline::PipelineLayout;
use vulkano::pipeline::PipelineShaderStageCreateInfo;
use vulkano::pipeline::graphics::GraphicsPipelineCreateInfo;
use vulkano::pipeline::graphics::color_blend::ColorBlendAttachmentState;
use vulkano::pipeline::graphics::color_blend::ColorBlendState;
use vulkano::pipeline::graphics::input_assembly::InputAssemblyState;
use vulkano::pipeline::graphics::multisample::MultisampleState;
use vulkano::pipeline::graphics::rasterization::RasterizationState;
use vulkano::pipeline::graphics::vertex_input::Vertex;
use vulkano::pipeline::graphics::vertex_input::VertexDefinition;
use vulkano::pipeline::graphics::viewport::Scissor;
use vulkano::pipeline::graphics::viewport::Viewport;
use vulkano::pipeline::graphics::viewport::ViewportState;
use vulkano::pipeline::layout::PipelineDescriptorSetLayoutCreateInfo;
use vulkano::render_pass::Framebuffer;
use vulkano::render_pass::Subpass;
use vulkano::sync::fence::Fence;
use vulkano::sync::fence::FenceCreateInfo;

mod vs {
  vulkano_shaders::shader! {
    ty: "vertex",
    src: r#"
#version 450

layout(location = 0) in vec2 position;

void main() {
  gl_Position = vec4(position, 0.0, 1.0);
}
"#,
  }
}

mod fs {
  vulkano_shaders::shader! {
    ty: "fragment",
    src: r#"
#version 450

layout(location = 0) out vec4 f_color;

void main() {
  f_color = vec4(1.0, 0.0, 0.0, 1.0);
}
"#,
  }
}

fn main() -> glib::ExitCode {
  gtk4_vulkan::load_epoxy();

  let application = gtk4::Application::builder()
    .application_id("com.example.vulkan-area")
    .build();

  application.connect_activate(build_ui);

  application.run()
}

fn build_ui(application: &gtk4::Application) {
  let window = gtk4::ApplicationWindow::new(application);
  window.set_title(Some("VulkanArea demo"));
  window.set_default_size(700, 512);

  let main_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);

  let vulkan_area = VulkanArea::new();
  vulkan_area.set_hexpand(true);
  vulkan_area.set_vexpand(true);
  vulkan_area.set_size_request(400, 400);

  let button_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
  button_box.set_valign(gtk4::Align::Start);

  let button1 = gtk4::Button::with_label("Button 1");
  let button2 = gtk4::Button::with_label("Another Button");

  button1.connect_clicked(|_| {
    println!("Button 1 Clicked!");
  });

  button2.connect_clicked(|_| {
    println!("Another Button Clicked!");
  });

  button_box.append(&button1);
  button_box.append(&button2);

  main_box.append(&vulkan_area);
  main_box.append(&button_box);

  window.set_child(Some(&main_box));

  // This signal will fire on first realize and after every resize.
  vulkan_area.connect_vulkan_ready(|area| {
    println!("VulkanArea is ready. Starting render thread...");
    start_vulkan_render_thread(area.clone());
  });

  window.present();
}

fn start_vulkan_render_thread(area: VulkanArea) {
  let handle = area.handle();

  thread::spawn(move || {
    let area_view = handle.mint();

    // Lock the mutex. The VulkanArea's resize handler will
    // block until this lock is released (i.e., when this thread exits).
    let _lock_guard = area_view.render_lock.lock().unwrap();

    let state = area_view.vulkan.unwrap();

    let cmd_buf_allocator = Arc::new(StandardCommandBufferAllocator::new(
      state.device.clone(),
      Default::default(),
    ));

    #[derive(BufferContents, Vertex)]
    #[repr(C)]
    struct Vertex {
      #[format(R32G32_SFLOAT)]
      position: [f32; 2],
    }

    let vertices = [
      Vertex {
        position: [-0.5, -0.25],
      },
      Vertex {
        position: [0.0, 0.5],
      },
      Vertex {
        position: [0.25, -0.1],
      },
    ];

    let vertex_buffer = Buffer::from_iter(
      state.memory_allocator.clone(),
      BufferCreateInfo {
        usage: BufferUsage::VERTEX_BUFFER,
        ..Default::default()
      },
      AllocationCreateInfo {
        memory_type_filter: MemoryTypeFilter::PREFER_DEVICE
          | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
        ..Default::default()
      },
      vertices,
    )
    .unwrap();

    let vs = vs::load(state.device.clone())
      .unwrap()
      .entry_point("main")
      .unwrap();
    let fs = fs::load(state.device.clone())
      .unwrap()
      .entry_point("main")
      .unwrap();

    let vertex_input_state = Vertex::per_vertex().definition(&vs).unwrap();

    let stages = smallvec![
      PipelineShaderStageCreateInfo::new(vs),
      PipelineShaderStageCreateInfo::new(fs),
    ];

    let pipeline_layout = PipelineLayout::new(
      state.device.clone(),
      PipelineDescriptorSetLayoutCreateInfo::from_stages(&stages)
        .into_pipeline_layout_create_info(state.device.clone())
        .unwrap(),
    )
    .unwrap();

    let render_pass = vulkano::single_pass_renderpass!(
      state.device.clone(),
      attachments: {
        color: {
          format: gtk4_vulkan::IMAGE_FORMAT,
          samples: 1,
          load_op: Clear,
          store_op: Store,
        },
      },
      pass: {
        color: [color],
        depth_stencil: {},
      },
    )
    .unwrap();

    let subpass = Subpass::from(render_pass.clone(), 0).unwrap();

    let pipeline = GraphicsPipeline::new(state.device.clone(), None, GraphicsPipelineCreateInfo {
      stages,
      vertex_input_state: Some(vertex_input_state),
      input_assembly_state: Some(InputAssemblyState::default()),
      viewport_state: Some(ViewportState {
        viewports: smallvec![Viewport::default()],
        ..Default::default()
      }),
      rasterization_state: Some(RasterizationState::default()),
      multisample_state: Some(MultisampleState::default()),
      color_blend_state: Some(ColorBlendState::with_attachment_states(
        subpass.num_color_attachments(),
        ColorBlendAttachmentState::default(),
      )),
      dynamic_state: [DynamicState::Viewport, DynamicState::Scissor]
        .into_iter()
        .collect(),
      subpass: Some(subpass.into()),
      ..GraphicsPipelineCreateInfo::layout(pipeline_layout.clone())
    })
    .unwrap();

    struct FrameState {
      fence: Arc<Fence>,
      framebuffer: Arc<Framebuffer>,
    }

    let mut previous_frame_state = Option::<FrameState>::None;

    while area_view.running.load(std::sync::atomic::Ordering::Relaxed) {
      if let Some(frame_state) = previous_frame_state.take() {
        match frame_state.fence.wait(Some(Duration::from_secs(1))) {
          Ok(_) => {}
          Err(VulkanError::Timeout) => {
            eprintln!("Warning: Previous frame fence wait timed out!");
          }
          Err(e) => {
            eprintln!("Error waiting for previous frame fence: {:?}", e);
            break;
          }
        }
      }

      let Some(state) = handle.mint().vulkan else {
        thread::sleep(std::time::Duration::from_millis(5));
        continue;
      };

      let framebuffer = state.framebuffer(render_pass.clone()).unwrap();

      let [width, height] = framebuffer.extent();

      let fence = Arc::new(
        Fence::new(state.device.clone(), FenceCreateInfo::default())
          .expect("Failed to create fence for current frame"),
      );

      let mut cbb = AutoCommandBufferBuilder::primary(
        cmd_buf_allocator.clone(),
        state.queue.queue_family_index(),
        CommandBufferUsage::OneTimeSubmit,
      )
      .unwrap();

      let viewport = Viewport {
        offset: [0.0, 0.0],
        extent: [width as f32, height as f32],
        depth_range: 0.0..=1.0,
      };

      let scissor = Scissor {
        offset: [0, 0],
        extent: [width, height],
      };

      unsafe {
        cbb
          .begin_render_pass(
            RenderPassBeginInfo {
              clear_values: vec![Some([0.0, 0.0, 0.0, 1.0].into())],
              render_area_extent: [width, height],
              ..RenderPassBeginInfo::framebuffer(framebuffer.clone())
            },
            SubpassBeginInfo::default(),
          )
          .unwrap()
          .bind_pipeline_graphics(pipeline.clone())
          .unwrap()
          .set_viewport(0, [viewport].into_iter().collect())
          .unwrap()
          .set_scissor(0, [scissor].into_iter().collect())
          .unwrap()
          .bind_vertex_buffers(0, vertex_buffer.clone())
          .unwrap()
          .draw(vertex_buffer.len() as u32, 1, 0, 0)
          .unwrap()
          .end_render_pass(Default::default())
          .unwrap();
      }

      let command_buffer: Arc<PrimaryAutoCommandBuffer> = cbb.build().unwrap();

      // If `running` is false, then the `shared_image` is not valid anymore,
      // and we should end this render thread.
      if !area_view.running.load(std::sync::atomic::Ordering::Relaxed) {
        break;
      }

      unsafe {
        let mut submit_info = SubmitInfo::default();
        submit_info
          .command_buffers
          .push(CommandBufferSubmitInfo::new(command_buffer));
        state.submit(&[submit_info], Some(&fence)).unwrap();
      }

      previous_frame_state = Some(FrameState { fence, framebuffer });
    }

    if let Some(frame_state) = previous_frame_state.take() {
      let _ = frame_state.fence.wait(None);
      if let Some(state) = handle.mint().vulkan {
        unsafe {
          state.device.wait_idle().unwrap();
        }
      }
      drop(frame_state.fence);
      drop(frame_state.framebuffer);
    }

    println!("Render thread exiting.");
  });
}
