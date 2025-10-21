mod imp;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;

use gtk4::glib;
use gtk4::prelude::ObjectExt;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use vulkano::Validated;
use vulkano::VulkanError;
use vulkano::command_buffer::CommandBufferSubmitInfo;
use vulkano::command_buffer::PrimaryCommandBufferAbstract;
use vulkano::command_buffer::SemaphoreSubmitInfo;
use vulkano::command_buffer::SubmitInfo;
use vulkano::device::Device;
use vulkano::device::Queue;
use vulkano::format::Format;
use vulkano::image::Image;
use vulkano::image::view::ImageView;
use vulkano::memory::allocator::StandardMemoryAllocator;
use vulkano::render_pass::Framebuffer;
use vulkano::render_pass::FramebufferCreateInfo;
use vulkano::render_pass::RenderPass;
use vulkano::sync::fence::Fence;
use vulkano::sync::semaphore::Semaphore;

/// The Vulkan format used by the VulkanArea texture.
pub const IMAGE_FORMAT: Format = Format::R8G8B8A8_UNORM;

glib::wrapper! {
  pub struct VulkanArea(ObjectSubclass<imp::VulkanArea>)
    @extends gtk4::GLArea, gtk4::Widget,
  @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl VulkanArea {
  #[allow(clippy::new_without_default)]
  pub fn new() -> Self { glib::Object::builder().build() }

  pub fn handle(&self) -> VulkanAreaHandle {
    VulkanAreaHandle {
      handle: self.imp().vulkan_state.clone(),
      running: self.imp().running.clone(),
      render_lock: self.imp().render_lock.clone(),
      widget_size: self.imp().widget_size.clone(),
    }
  }

  /// Connect to this signal to know when to start the render thread.
  /// It fires on initial realization and after every resize.
  pub fn connect_vulkan_ready<F: Fn(&Self) + 'static>(&self, f: F) -> glib::SignalHandlerId {
    self.connect_local("vulkan-ready", false, move |args| {
      let obj = args[0]
        .get::<Self>()
        .expect("Signal argument mismatch: Expected VulkanArea");
      f(&obj);
      None
    })
  }
}

#[derive(Clone)]
pub struct VulkanAreaHandle {
  handle: Arc<RwLock<Option<imp::VulkanState>>>,
  running: Arc<AtomicBool>,
  render_lock: Arc<Mutex<()>>,
  widget_size: Arc<RwLock<(u32, u32)>>,
}

impl VulkanAreaHandle {
  pub fn mint(&self) -> VulkanAreaView {
    let state_guard = self.handle.read().unwrap();
    let state = state_guard.as_ref();
    VulkanAreaView {
      vulkan: state.map(|s| VulkanStateView {
        device: s.device.clone(),
        queue: s.queue.clone(),
        memory_allocator: s.memory_allocator.clone(),
        shared_image: s.shared_image.clone(),
        gl_ready_sem: s.gl_ready_sem.clone(),
        vk_done_sem: s.vk_done_sem.clone(),
        widget_size: self.widget_size.clone(),
      }),
      running: self.running.clone(),
      render_lock: self.render_lock.clone(),
    }
  }
}

#[derive(Clone)]
pub struct VulkanAreaView {
  pub vulkan: Option<VulkanStateView>,
  pub running: Arc<AtomicBool>,
  pub render_lock: Arc<Mutex<()>>,
}

#[derive(Clone)]
pub struct VulkanStateView {
  pub device: Arc<Device>,
  pub queue: Arc<Queue>,
  pub memory_allocator: Arc<StandardMemoryAllocator>,
  pub shared_image: Arc<Image>,
  pub gl_ready_sem: Arc<Semaphore>,
  pub vk_done_sem: Arc<Semaphore>,
  pub widget_size: Arc<RwLock<(u32, u32)>>,
}

impl VulkanStateView {
  pub fn framebuffer(
    &self,
    render_pass: Arc<RenderPass>,
  ) -> Result<Arc<Framebuffer>, Validated<VulkanError>> {
    let image_view = ImageView::new_default(self.shared_image.clone())?;
    let dimensions = self.widget_size.read().unwrap();
    let alloc_extent = self.shared_image.extent();
    Framebuffer::new(render_pass, FramebufferCreateInfo {
      attachments: vec![image_view.clone()],
      extent: [
        std::cmp::min(dimensions.0, alloc_extent[0]),
        std::cmp::min(dimensions.1, alloc_extent[1]),
      ],
      ..Default::default()
    })
  }

  /// Use this to submit a command buffer, it will make sure that the
  /// appropriate semaphores are set up.
  #[allow(clippy::missing_safety_doc)]
  pub unsafe fn submit(
    &self,
    submit_infos: &[SubmitInfo],
    fence: Option<&Arc<Fence>>,
  ) -> Result<(), Validated<VulkanError>> {
    let mut submit_infos = submit_infos.to_vec();
    for submit_info in &mut submit_infos {
      submit_info
        .wait_semaphores
        .push(SemaphoreSubmitInfo::new(self.gl_ready_sem.clone()));
      submit_info
        .signal_semaphores
        .push(SemaphoreSubmitInfo::new(self.vk_done_sem.clone()));
    }
    self
      .queue
      .with(|mut q| unsafe { q.submit(&submit_infos, fence) })
  }

  #[allow(clippy::missing_safety_doc)]
  pub unsafe fn submit_easy(
    &self,
    command_buffer: Arc<dyn PrimaryCommandBufferAbstract>,
    fence: Option<&Arc<Fence>>,
  ) -> Result<(), Validated<VulkanError>> {
    let mut submit_info = SubmitInfo::default();
    submit_info
      .command_buffers
      .push(CommandBufferSubmitInfo::new(command_buffer));
    unsafe { self.submit(&[submit_info], fence) }
  }
}

pub fn load_epoxy() {
  #[cfg(target_os = "macos")]
  let library = unsafe { libloading::os::unix::Library::new("libepoxy.0.dylib") }.unwrap();
  #[cfg(all(unix, not(target_os = "macos")))]
  let library = unsafe { libloading::os::unix::Library::new("libepoxy.so.0") }.unwrap();
  #[cfg(windows)]
  let library = libloading::os::windows::Library::open_already_loaded("libepoxy-0.dll")
    .or_else(|_| libloading::os::windows::Library::open_already_loaded("epoxy-0.dll"))
    .unwrap();

  epoxy2::load_with(|name| {
    unsafe { library.get::<_>(name.as_bytes()) }
      .map(|symbol| *symbol)
      .unwrap_or(std::ptr::null())
  });
}
