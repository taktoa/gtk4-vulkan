use std::cell::RefCell;
use std::ffi::CString;
use std::mem::MaybeUninit;
use std::os::fd::IntoRawFd;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use epoxy2 as gl;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use vulkano::VulkanLibrary;
use vulkano::device::physical::PhysicalDeviceType;
use vulkano::device::*;
use vulkano::image::sys::RawImage;
use vulkano::image::*;
use vulkano::instance::*;
use vulkano::memory::allocator::*;
use vulkano::memory::*;
use vulkano::sync::semaphore::*;

/// Holds all Vulkan-side objects
pub struct VulkanState {
  pub device: Arc<Device>,
  pub queue: Arc<Queue>,
  pub memory_allocator: Arc<StandardMemoryAllocator>,
  pub shared_image: Arc<Image>,
  pub image_memory_fd: RawFd,
  pub image_memory_size: u64,
  /// Vulkan WAITS on this. GL SIGNALS it.
  pub gl_ready_sem: Arc<Semaphore>,
  /// Vulkan SIGNALS this. GL WAITS on it.
  pub vk_done_sem: Arc<Semaphore>,
  pub gl_ready_fd: RawFd,
  pub vk_done_fd: RawFd,
}

/// Holds all OpenGL-side objects
struct GlState {
  /// The GL texture ID that imports the Vulkan memory
  shared_texture_gl_id: gl::types::GLuint,
  /// The GL memory object that wraps the Vulkan memory FD
  shared_texture_memory_obj: gl::types::GLuint,
  /// GL WAITS on this. Vulkan SIGNALS it.
  vk_done_sem_gl_id: gl::types::GLuint,
  /// GL SIGNALS this. Vulkan WAITS on it.
  gl_ready_sem_gl_id: gl::types::GLuint,

  // GL objects for rendering a simple textured quad
  program: gl::types::GLuint,
  vao: gl::types::GLuint,
  vbo: gl::types::GLuint,
  u_tex_scale_loc: gl::types::GLint,
  u_our_texture_loc: gl::types::GLint,
}

#[derive(Default)]
pub struct VulkanArea {
  pub(crate) vulkan_state: Arc<RwLock<Option<VulkanState>>>,
  gl_state: RwLock<Option<GlState>>,

  pub(crate) running: Arc<AtomicBool>,
  pub(crate) render_lock: Arc<Mutex<()>>,
  pub(crate) widget_size: Arc<RwLock<(u32, u32)>>,

  allocated_size: RefCell<(u32, u32)>,

  gl_driver_uuid: OnceLock<[u8; 16]>,
  gl_device_uuids: OnceLock<Vec<[u8; 16]>>,

  shrink_timer: RefCell<Option<glib::SourceId>>,
}

#[glib::object_subclass]
impl ObjectSubclass for VulkanArea {
  const NAME: &'static str = "VulkanArea";
  type Type = super::VulkanArea;
  type ParentType = gtk4::GLArea;

  fn new() -> Self {
    Self {
      vulkan_state: Arc::new(RwLock::new(None)),
      gl_state: RwLock::new(None),
      running: Arc::new(AtomicBool::new(false)),
      render_lock: Arc::new(Mutex::new(())),
      widget_size: Arc::new(RwLock::new((0, 0))),
      allocated_size: RefCell::new((0, 0)),
      gl_driver_uuid: OnceLock::new(),
      gl_device_uuids: OnceLock::new(),
      shrink_timer: RefCell::new(None),
    }
  }
}

impl ObjectImpl for VulkanArea {
  fn signals() -> &'static [glib::subclass::Signal] {
    static SIGNALS: LazyLock<Vec<glib::subclass::Signal>> =
      LazyLock::new(|| vec![glib::subclass::Signal::builder("vulkan-ready").build()]);
    SIGNALS.as_ref()
  }

  fn constructed(&self) { self.parent_constructed(); }
}

impl WidgetImpl for VulkanArea {
  fn realize(&self) {
    self.parent_realize();
    let widget = self.obj();

    widget.make_current();
    if widget.error().is_some() {
      return;
    }

    // Initial allocated size is just widget size
    let width = (widget.width() as u32).max(1);
    let height = (widget.height() as u32).max(1);
    *(self.widget_size.write().unwrap()) = (width, height);
    *(self.allocated_size.borrow_mut()) = (width, height);

    let extensions_str = unsafe { get_gl_extensions_list() };
    if !unsafe { check_gl_extensions(&extensions_str) } {
      panic!(concat!(
        "Error: Missing required GL extensions for Vulkan interop.\n",
        "Required: GL_EXT_memory_object, GL_EXT_memory_object_fd, GL_EXT_semaphore, GL_EXT_semaphore_fd\n",
      ));
    }

    let (driver_uuid, device_uuids) = unsafe { (get_gl_driver_uuid(), get_gl_device_uuids()) };
    self.gl_driver_uuid.set(driver_uuid).unwrap();
    self.gl_device_uuids.set(device_uuids.clone()).unwrap();

    let width = (widget.width() as u32).max(1);
    let height = (widget.height() as u32).max(1);

    let vulkan_state = unsafe { Self::init_vulkan(driver_uuid, device_uuids, width, height) }
      .expect("Failed to initialize Vulkan");

    let gl_state = unsafe {
      self.init_gl(
        vulkan_state.image_memory_fd,
        vulkan_state.image_memory_size,
        vulkan_state.gl_ready_fd,
        vulkan_state.vk_done_fd,
        width,
        height,
      )
    }
    .expect("Failed to initialize OpenGL objects");

    unsafe {
      gl::SignalSemaphoreEXT(
        gl_state.gl_ready_sem_gl_id,
        0,
        ptr::null(),
        0,
        ptr::null(),
        ptr::null(),
      );
      gl::Finish();
    }

    *self.vulkan_state.write().unwrap() = Some(vulkan_state);
    *self.gl_state.write().unwrap() = Some(gl_state);

    self.running.store(true, Ordering::Relaxed);
    self.obj().emit_by_name::<()>("vulkan-ready", &[]);
  }

  fn unrealize(&self) {
    let widget = self.obj();
    widget.make_current();

    if let Some(source_id) = self.shrink_timer.borrow_mut().take() {
      source_id.remove();
    }

    self.running.store(false, Ordering::Relaxed);

    if let Some(gl_state) = self.gl_state.read().unwrap().as_ref() {
      unsafe {
        gl::SignalSemaphoreEXT(
          gl_state.gl_ready_sem_gl_id,
          0,
          ptr::null(),
          0,
          ptr::null(),
          ptr::null(),
        );
        gl::Flush();
      }
    }

    let _lock = self.render_lock.lock().unwrap();

    if let Some(vk_state) = self.vulkan_state.read().unwrap().as_ref() {
      unsafe {
        vk_state
          .device
          .wait_idle()
          .expect("Failed to wait for device idle");
      }
    }

    if let Some(gl_state) = self.gl_state.write().unwrap().take() {
      unsafe {
        gl::DeleteProgram(gl_state.program);
        gl::DeleteVertexArrays(1, &gl_state.vao);
        gl::DeleteBuffers(1, &gl_state.vbo);
        gl::DeleteTextures(1, &gl_state.shared_texture_gl_id);
        gl::DeleteMemoryObjectsEXT(1, &gl_state.shared_texture_memory_obj);
        gl::DeleteSemaphoresEXT(1, &gl_state.gl_ready_sem_gl_id);
        gl::DeleteSemaphoresEXT(1, &gl_state.vk_done_sem_gl_id);
      }
    }

    self.vulkan_state.write().unwrap().take();

    self.parent_unrealize();
  }
}

impl GLAreaImpl for VulkanArea {
  fn render(&self, _context: &gtk4::gdk::GLContext) -> glib::Propagation {
    if let (Some(gl_state), Some(_vulkan_state)) = (
      self.gl_state.read().unwrap().as_ref(),
      self.vulkan_state.read().unwrap().as_ref(),
    ) {
      unsafe {
        let src_layout = gl::LAYOUT_GENERAL_EXT;
        gl::WaitSemaphoreEXT(
          gl_state.vk_done_sem_gl_id,
          0,
          ptr::null(),
          1,
          &gl_state.shared_texture_gl_id,
          &src_layout,
        );

        let scale = self.obj().scale_factor();
        let width = self.obj().width();
        let height = self.obj().height();
        gl::Viewport(0, 0, width * scale, height * scale);

        let (alloc_width, alloc_height) = *self.allocated_size.borrow();
        // Prevent divide-by-zero if realize hasn't happened yet
        if alloc_width == 0 || alloc_height == 0 {
          return glib::Propagation::Stop;
        }

        let tex_scale_x = (width as f32) / (alloc_width as f32);
        let tex_scale_y = (height as f32) / (alloc_height as f32);

        gl::ClearColor(0.0, 0.0, 0.0, 0.0);
        gl::Clear(gl::COLOR_BUFFER_BIT);

        gl::UseProgram(gl_state.program);
        gl::Uniform2f(gl_state.u_tex_scale_loc, tex_scale_x, tex_scale_y);
        gl::Uniform1i(gl_state.u_our_texture_loc, 0);

        gl::BindVertexArray(gl_state.vao);
        gl::ActiveTexture(gl::TEXTURE0);
        gl::BindTexture(gl::TEXTURE_2D, gl_state.shared_texture_gl_id);
        gl::DrawArrays(gl::TRIANGLE_STRIP, 0, 4);
        gl::BindVertexArray(0);
        gl::UseProgram(0);

        let dst_layout = gl::LAYOUT_GENERAL_EXT;
        gl::SignalSemaphoreEXT(
          gl_state.gl_ready_sem_gl_id,
          0,
          ptr::null(),
          1,
          &gl_state.shared_texture_gl_id,
          &dst_layout,
        );
        gl::Flush();
      }
    }

    self.obj().queue_render();
    glib::Propagation::Stop
  }

  fn resize(&self, width: i32, height: i32) {
    self.parent_resize(width, height);
    let widget = self.obj();

    if self.vulkan_state.read().unwrap().is_none() {
      return;
    }

    if let Some(source_id) = self.shrink_timer.borrow_mut().take() {
      source_id.remove();
    }

    let new_width = (width as u32).max(1);
    let new_height = (height as u32).max(1);

    *self.widget_size.write().unwrap() = (new_width, new_height);

    let (alloc_width, alloc_height) = *self.allocated_size.borrow();

    if new_width > alloc_width || new_height > alloc_height {
      let new_alloc_width = (std::cmp::max(new_width, alloc_width) as f32 * 1.2).ceil() as u32;
      let new_alloc_height = (std::cmp::max(new_height, alloc_height) as f32 * 1.2).ceil() as u32;

      println!(
        "VulkanArea growing to {}x{} -> Reallocating texture from {}x{} to {}x{}",
        new_width, new_height, alloc_width, alloc_height, new_alloc_width, new_alloc_height
      );
      self.reallocate_resources(new_alloc_width, new_alloc_height);
      return;
    }

    let shrink_threshold_x = (alloc_width as f32 * 0.8).floor() as u32;
    let shrink_threshold_y = (alloc_height as f32 * 0.8).floor() as u32;

    if new_width < shrink_threshold_x && new_height < shrink_threshold_y {
      let widget_clone = widget.clone();
      let source_id = glib::timeout_add_seconds_local(3, move || {
        widget_clone.imp().perform_shrink();
        widget_clone.imp().shrink_timer.borrow_mut().take();
        glib::ControlFlow::Break
      });
      *self.shrink_timer.borrow_mut() = Some(source_id);
    }
  }
}

impl VulkanArea {
  fn perform_shrink(&self) {
    let widget = self.obj();
    let (current_width, current_height) = (
      (widget.width() as u32).max(1),
      (widget.height() as u32).max(1),
    );
    let (alloc_width, alloc_height) = *self.allocated_size.borrow();

    let shrink_threshold_x = (alloc_width as f32 / 1.2).floor() as u32;
    let shrink_threshold_y = (alloc_height as f32 / 1.2).floor() as u32;

    if current_width < shrink_threshold_x && current_height < shrink_threshold_y {
      let new_alloc_width = (current_width as f32 * 1.2).ceil() as u32;
      let new_alloc_height = (current_height as f32 * 1.2).ceil() as u32;

      println!(
        "Shrink timer fired. Reallocating texture from {}x{} to {}x{}",
        alloc_width, alloc_height, new_alloc_width, new_alloc_height
      );
      self.reallocate_resources(new_alloc_width, new_alloc_height);
    } else {
      println!("Shrink timer fired, but window is large again. Aborting shrink.");
    }
  }

  fn reallocate_resources(&self, new_alloc_width: u32, new_alloc_height: u32) {
    let widget = self.obj();
    widget.make_current();

    self.running.store(false, Ordering::Relaxed);

    if let Some(gl_state) = self.gl_state.read().unwrap().as_ref() {
      unsafe {
        gl::SignalSemaphoreEXT(
          gl_state.gl_ready_sem_gl_id,
          0,
          ptr::null(),
          0,
          ptr::null(),
          ptr::null(),
        );
        gl::Flush();
      }
    }

    println!("Resize: Waiting for render thread lock...");
    let _lock = self.render_lock.lock().unwrap();
    println!("Resize: Got lock. Re-initializing resources.");

    if let Some(vk_state) = self.vulkan_state.read().unwrap().as_ref() {
      println!("Reallocate: Waiting for Vulkan device idle...");
      unsafe {
        vk_state
          .device
          .wait_idle()
          .expect("Failed to wait for device idle");
      }
      println!("Reallocate: Vulkan device is idle.");
    }

    if let Some(gl_state) = self.gl_state.write().unwrap().take() {
      unsafe {
        gl::DeleteProgram(gl_state.program);
        gl::DeleteVertexArrays(1, &gl_state.vao);
        gl::DeleteBuffers(1, &gl_state.vbo);
        gl::DeleteTextures(1, &gl_state.shared_texture_gl_id);
        gl::DeleteMemoryObjectsEXT(1, &gl_state.shared_texture_memory_obj);
        gl::DeleteSemaphoresEXT(1, &gl_state.gl_ready_sem_gl_id);
        gl::DeleteSemaphoresEXT(1, &gl_state.vk_done_sem_gl_id);
      }
    }
    self.vulkan_state.write().unwrap().take();

    let (driver_uuid, device_uuids) = (
      *self.gl_driver_uuid.get().expect("GL driver UUID not set"),
      self.gl_device_uuids.get().expect("GL device UUIDs not set"),
    );

    let new_vulkan_state = unsafe {
      Self::init_vulkan(
        driver_uuid,
        device_uuids.clone(),
        new_alloc_width,
        new_alloc_height,
      )
    }
    .expect("Failed to re-init Vulkan");

    let new_gl_state = unsafe {
      self.init_gl(
        new_vulkan_state.image_memory_fd,
        new_vulkan_state.image_memory_size,
        new_vulkan_state.gl_ready_fd,
        new_vulkan_state.vk_done_fd,
        new_alloc_width,
        new_alloc_height,
      )
    }
    .expect("Failed to re-init GL");

    unsafe {
      gl::SignalSemaphoreEXT(
        new_gl_state.gl_ready_sem_gl_id,
        0,
        ptr::null(),
        0,
        ptr::null(),
        ptr::null(),
      );
      gl::Finish();
    }

    *self.vulkan_state.write().unwrap() = Some(new_vulkan_state);
    *self.gl_state.write().unwrap() = Some(new_gl_state);
    *(self.allocated_size.borrow_mut()) = (new_alloc_width, new_alloc_height);

    self.running.store(true, Ordering::Relaxed);
    self.obj().emit_by_name::<()>("vulkan-ready", &[]);
  }

  pub fn get_shared_image(&self) -> Option<Arc<Image>> {
    self
      .vulkan_state
      .read()
      .unwrap()
      .as_ref()
      .map(|s| s.shared_image.clone())
  }

  unsafe fn init_vulkan(
    gl_driver_uuid: [u8; 16],
    gl_device_uuids: Vec<[u8; 16]>,
    width: u32,
    height: u32,
  ) -> Result<VulkanState, Box<dyn std::error::Error>> {
    let library = VulkanLibrary::new()?;
    let required_instance_extensions = InstanceExtensions {
      khr_external_memory_capabilities: true,
      khr_external_semaphore_capabilities: true,
      ..InstanceExtensions::empty()
    };
    let instance = Instance::new(library, InstanceCreateInfo {
      enabled_extensions: required_instance_extensions,
      ..Default::default()
    })?;
    println!("Enabled layers: {:?}", Instance::enabled_layers(&instance));

    let required_device_extensions = DeviceExtensions {
      khr_external_memory: true,
      khr_external_memory_fd: true,
      khr_external_semaphore: true,
      khr_external_semaphore_fd: true,
      ..Default::default()
    };

    let (physical_device, queue_family_index) = instance
      .enumerate_physical_devices()?
      .filter(|p| {
        p.supported_extensions()
          .contains(&required_device_extensions)
      })
      .filter_map(|p| {
        p.queue_family_properties()
          .iter()
          .enumerate()
          .position(|(_, q)| q.queue_flags.intersects(QueueFlags::GRAPHICS))
          .map(|i| (p, i as u32))
      })
      .filter(|(p, _)| p.properties().driver_uuid.unwrap() == gl_driver_uuid)
      .filter(|(p, _)| gl_device_uuids.contains(&p.properties().device_uuid.unwrap()))
      .min_by_key(|(p, _)| match p.properties().device_type {
        PhysicalDeviceType::DiscreteGpu => 0,
        PhysicalDeviceType::IntegratedGpu => 1,
        _ => 2,
      })
      .ok_or("No matching Vulkan device found for the current GL context.")?;

    println!(
      "Using Vulkan device: {}",
      physical_device.properties().device_name
    );

    let (device, mut queues) = Device::new(physical_device, DeviceCreateInfo {
      enabled_extensions: required_device_extensions,
      queue_create_infos: vec![QueueCreateInfo {
        queue_family_index,
        ..Default::default()
      }],
      ..Default::default()
    })?;

    let queue = queues.next().unwrap();

    let memory_allocator = Arc::new(StandardMemoryAllocator::new_default(device.clone()));

    let raw_image = RawImage::new(device.clone(), ImageCreateInfo {
      flags: ImageCreateFlags::MUTABLE_FORMAT,
      image_type: ImageType::Dim2d,
      format: crate::IMAGE_FORMAT,
      extent: [width, height, 1],
      usage: ImageUsage::SAMPLED
        | ImageUsage::COLOR_ATTACHMENT
        | ImageUsage::TRANSFER_SRC
        | ImageUsage::TRANSFER_DST,
      external_memory_handle_types: ExternalMemoryHandleTypes::OPAQUE_FD,
      ..Default::default()
    })
    .unwrap();

    let image_requirements = raw_image.memory_requirements()[0];

    let image_memory = DeviceMemory::allocate(device.clone(), MemoryAllocateInfo {
      allocation_size: image_requirements.layout.size(),
      memory_type_index: memory_allocator
        .find_memory_type_index(
          image_requirements.memory_type_bits,
          MemoryTypeFilter::PREFER_DEVICE,
        )
        .unwrap(),
      dedicated_allocation: Some(DedicatedAllocation::Image(&raw_image)),
      export_handle_types: ExternalMemoryHandleTypes::OPAQUE_FD,
      ..Default::default()
    })
    .unwrap();

    let image_memory_size = image_memory.allocation_size();
    let image_memory_fd_file = image_memory
      .export_fd(ExternalMemoryHandleType::OpaqueFd)
      .unwrap();
    let image_memory_fd_raw = image_memory_fd_file.into_raw_fd();

    let shared_image = Arc::new(
      raw_image
        .bind_memory([ResourceMemory::new_dedicated(image_memory)])
        .map_err(|(err, _, _)| err)
        .unwrap(),
    );

    let sem_create_info = SemaphoreCreateInfo {
      export_handle_types: ExternalSemaphoreHandleTypes::OPAQUE_FD,
      ..Default::default()
    };
    let gl_ready_sem = Arc::new(Semaphore::new(device.clone(), sem_create_info.clone())?);
    let vk_done_sem = Arc::new(Semaphore::new(device.clone(), sem_create_info.clone())?);

    let gl_ready_fd_file =
      unsafe { gl_ready_sem.export_fd(ExternalSemaphoreHandleType::OpaqueFd)? };
    let vk_done_fd_file = unsafe { vk_done_sem.export_fd(ExternalSemaphoreHandleType::OpaqueFd)? };

    let gl_ready_fd = gl_ready_fd_file.into_raw_fd();
    let vk_done_fd = vk_done_fd_file.into_raw_fd();

    Ok(VulkanState {
      device,
      queue,
      memory_allocator,
      shared_image,

      image_memory_fd: image_memory_fd_raw,
      image_memory_size,
      gl_ready_sem,
      vk_done_sem,
      gl_ready_fd,
      vk_done_fd,
    })
  }

  unsafe fn init_gl(
    &self,
    image_fd: RawFd,
    image_size: u64,
    gl_ready_fd: RawFd,
    vk_done_fd: RawFd,
    width: u32,
    height: u32,
  ) -> Result<GlState, Box<dyn std::error::Error>> {
    unsafe {
      let mut shared_texture_gl_id = 0;
      gl::GenTextures(1, &mut shared_texture_gl_id);
      check_gl_error("glGenTextures");
      gl::BindTexture(gl::TEXTURE_2D, shared_texture_gl_id);
      check_gl_error("glBindTexture");

      gl::TexParameteri(
        gl::TEXTURE_2D,
        gl::TEXTURE_TILING_EXT,
        gl::OPTIMAL_TILING_EXT as i32,
      );
      check_gl_error("glTexParameteri TEXTURE_TILING_EXT");

      let mut shared_texture_memory_obj = 0;
      gl::CreateMemoryObjectsEXT(1, &mut shared_texture_memory_obj);
      check_gl_error("glCreateMemoryObjectsEXT");

      gl::MemoryObjectParameterivEXT(
        shared_texture_memory_obj,
        gl::DEDICATED_MEMORY_OBJECT_EXT,
        &(gl::TRUE as gl::types::GLint),
      );
      check_gl_error("glMemoryObjectParameterivEXT DEDICATED");

      gl::ImportMemoryFdEXT(
        shared_texture_memory_obj,
        image_size,
        gl::HANDLE_TYPE_OPAQUE_FD_EXT,
        image_fd,
      );
      check_gl_error("glImportMemoryFdEXT");

      gl::TexStorageMem2DEXT(
        gl::TEXTURE_2D,
        1,
        gl::RGBA8,
        width as i32,
        height as i32,
        shared_texture_memory_obj,
        0,
      );
      check_gl_error("glTexStorageMem2DEXT");

      gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
      check_gl_error("glTexParameteri MIN_FILTER");
      gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
      check_gl_error("glTexParameteri MAG_FILTER");
      gl::BindTexture(gl::TEXTURE_2D, 0);
      check_gl_error("glBindTexture 0");

      let mut vk_done_sem_gl_id = 0;
      let mut gl_ready_sem_gl_id = 0;
      gl::GenSemaphoresEXT(1, &mut vk_done_sem_gl_id);
      check_gl_error("glGenSemaphoresEXT vk_done");
      gl::GenSemaphoresEXT(1, &mut gl_ready_sem_gl_id);
      check_gl_error("glGenSemaphoresEXT gl_ready");

      gl::ImportSemaphoreFdEXT(vk_done_sem_gl_id, gl::HANDLE_TYPE_OPAQUE_FD_EXT, vk_done_fd);
      check_gl_error("glImportSemaphoreFdEXT vk_done");
      gl::ImportSemaphoreFdEXT(
        gl_ready_sem_gl_id,
        gl::HANDLE_TYPE_OPAQUE_FD_EXT,
        gl_ready_fd,
      );
      check_gl_error("glImportSemaphoreFdEXT gl_ready");

      let vs = compile_shader(VS_SRC_GLES, gl::VERTEX_SHADER)?;
      let fs = compile_shader(FS_SRC_GLES, gl::FRAGMENT_SHADER)?;
      let program = link_program(vs, fs)?;
      gl::DeleteShader(vs);
      check_gl_error("glDeleteShader");
      gl::DeleteShader(fs);
      check_gl_error("glDeleteShader");

      let u_tex_scale_loc = gl::GetUniformLocation(program, c"u_tex_scale".as_ptr() as *const _);
      check_gl_error("glGetUniformLocation");
      let u_our_texture_loc = gl::GetUniformLocation(program, c"ourTexture".as_ptr() as *const _);
      check_gl_error("glGetUniformLocation ourTexture");

      let quad_vertices: [f32; 16] = [
        -1.0, -1.0, 0.0, 0.0, 1.0, -1.0, 1.0, 0.0, -1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0,
      ];

      let (mut vao, mut vbo) = (0, 0);
      gl::GenVertexArrays(1, &mut vao);
      check_gl_error("glGenVertexArrays");
      gl::GenBuffers(1, &mut vbo);
      check_gl_error("glGenBuffers");

      gl::BindVertexArray(vao);
      check_gl_error("glBindVertexArray");
      gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
      check_gl_error("glBindBuffer");
      gl::BufferData(
        gl::ARRAY_BUFFER,
        (quad_vertices.len() * std::mem::size_of::<f32>()) as isize,
        quad_vertices.as_ptr() as *const _,
        gl::STATIC_DRAW,
      );
      check_gl_error("glBufferData");

      let stride = (4 * std::mem::size_of::<f32>()) as i32;
      gl::VertexAttribPointer(0, 2, gl::FLOAT, gl::FALSE, stride, ptr::null());
      check_gl_error("glVertexAttribPointer 0");
      gl::EnableVertexAttribArray(0);
      check_gl_error("glEnableVertexAttribArray 0");
      let tex_offset = (2 * std::mem::size_of::<f32>()) as *const _;
      gl::VertexAttribPointer(1, 2, gl::FLOAT, gl::FALSE, stride, tex_offset);
      check_gl_error("glVertexAttribPointer 1");
      gl::EnableVertexAttribArray(1);
      check_gl_error("glEnableVertexAttribArray 1");

      gl::BindBuffer(gl::ARRAY_BUFFER, 0);
      check_gl_error("glBindBuffer 0");
      gl::BindVertexArray(0);
      check_gl_error("glBindVertexArray 0");

      Ok(GlState {
        shared_texture_gl_id,
        shared_texture_memory_obj,
        vk_done_sem_gl_id,
        gl_ready_sem_gl_id,
        program,
        vao,
        vbo,
        u_tex_scale_loc,
        u_our_texture_loc,
      })
    }
  }
}

unsafe fn check_gl_extensions(extensions_str: &str) -> bool {
  let required = [
    "GL_EXT_memory_object",
    "GL_EXT_memory_object_fd",
    "GL_EXT_semaphore",
    "GL_EXT_semaphore_fd",
  ];

  let extensions: Vec<&str> = extensions_str.split_whitespace().collect();

  let mut all_present = true;
  for ext in required {
    if !extensions.contains(&ext) {
      eprintln!("Missing GL Extension: {}", ext);
      all_present = false;
    }
  }
  all_present
}

unsafe fn get_gl_extensions_list() -> String {
  let exts_ptr = unsafe { gl::GetString(gl::EXTENSIONS) };
  if exts_ptr.is_null() {
    eprintln!("Warning: glGetString(GL_EXTENSIONS) returned null.");
    return String::new();
  }
  let exts_cstr = unsafe { std::ffi::CStr::from_ptr(exts_ptr as *const i8) };
  exts_cstr.to_string_lossy().into_owned()
}

unsafe fn get_gl_driver_uuid() -> [u8; 16] {
  let mut data = [0u8; 16];
  unsafe {
    gl::GetUnsignedBytevEXT(gl::DRIVER_UUID_EXT, data.as_mut_ptr());
  }
  data
}

unsafe fn get_gl_device_uuids() -> Vec<[u8; 16]> {
  let mut n = MaybeUninit::<i32>::uninit();
  let n = unsafe {
    gl::GetIntegerv(gl::NUM_DEVICE_UUIDS_EXT, n.as_mut_ptr());
    n.assume_init()
  };

  let mut res = Vec::with_capacity(n as usize);
  for i in 0..n {
    let mut data = [0u8; 16];
    unsafe {
      gl::GetUnsignedBytei_vEXT(gl::DEVICE_UUID_EXT, i as u32, data.as_mut_ptr());
    }
    res.push(data);
  }
  res
}

const VS_SRC_GLES: &str = r#"
#version 300 es
layout(location = 0) in vec2 aPos;
layout(location = 1) in vec2 aTexCoords;
out vec2 vTexCoords;

uniform vec2 u_tex_scale;

void main() {
    gl_Position = vec4(aPos.x, aPos.y, 0.0, 1.0);
    vTexCoords = aTexCoords * u_tex_scale;
}
"#;

const FS_SRC_GLES: &str = r#"
#version 300 es
precision mediump float;
out vec4 f_color;
in vec2 vTexCoords;
uniform sampler2D ourTexture;
void main() {
    f_color = texture(ourTexture, vTexCoords);
}
"#;

fn compile_shader(src: &str, ty: gl::types::GLenum) -> Result<gl::types::GLuint, String> {
  unsafe {
    let shader = gl::CreateShader(ty);
    let c_str = CString::new(src.as_bytes()).unwrap();
    gl::ShaderSource(shader, 1, &c_str.as_ptr(), ptr::null());
    gl::CompileShader(shader);

    let mut status = gl::FALSE as gl::types::GLint;
    gl::GetShaderiv(shader, gl::COMPILE_STATUS, &mut status);

    if status != (gl::TRUE as gl::types::GLint) {
      let mut len = 0;
      gl::GetShaderiv(shader, gl::INFO_LOG_LENGTH, &mut len);
      let mut buf = Vec::with_capacity(len as usize);
      buf.resize((len as usize) - 1, 0);
      gl::GetShaderInfoLog(
        shader,
        len,
        ptr::null_mut(),
        buf.as_mut_ptr() as *mut gl::types::GLchar,
      );
      return Err(String::from_utf8(buf).unwrap_or_else(|e| e.to_string()));
    }
    Ok(shader)
  }
}

fn link_program(vs: u32, fs: u32) -> Result<gl::types::GLuint, String> {
  unsafe {
    let program = gl::CreateProgram();
    gl::AttachShader(program, vs);
    gl::AttachShader(program, fs);
    gl::LinkProgram(program);

    let mut status = gl::FALSE as gl::types::GLint;
    gl::GetProgramiv(program, gl::LINK_STATUS, &mut status);

    if status != (gl::TRUE as gl::types::GLint) {
      let mut len: gl::types::GLint = 0;
      gl::GetProgramiv(program, gl::INFO_LOG_LENGTH, &mut len);
      let mut buf = Vec::with_capacity(len as usize);
      buf.resize((len as usize) - 1, 0);
      gl::GetProgramInfoLog(
        program,
        len,
        ptr::null_mut(),
        buf.as_mut_ptr() as *mut gl::types::GLchar,
      );
      return Err(String::from_utf8(buf).unwrap_or_else(|e| e.to_string()));
    }
    Ok(program)
  }
}

fn check_gl_error(label: &str) {
  let err = unsafe { gl::GetError() };
  if err != gl::NO_ERROR {
    eprintln!("OpenGL Error ({}) at {}: {}", err, label, match err {
      gl::INVALID_ENUM => "INVALID_ENUM",
      gl::INVALID_VALUE => "INVALID_VALUE",
      gl::INVALID_OPERATION => "INVALID_OPERATION",
      gl::INVALID_FRAMEBUFFER_OPERATION => "INVALID_FRAMEBUFFER_OPERATION",
      gl::OUT_OF_MEMORY => "OUT_OF_MEMORY",
      _ => "Unknown Error",
    });
  }
}
