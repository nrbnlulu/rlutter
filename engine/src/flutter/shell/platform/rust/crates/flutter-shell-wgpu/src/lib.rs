//! The one unsafe Rust component that exposes wgpu's Vulkan objects to the
//! private Flutter engine bridge. Rust retains ownership of every object.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "macos")]
mod macos_vulkan;

// This module is Vulkan/wgpu code with no Linux-specific dependencies; it
// currently builds for every platform that has a working `ash`/`wgpu`
// Vulkan target dependency block in Cargo.toml (Linux, Windows, and Android).
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
mod vulkan {
    use ash::vk::Handle as _;
    use flutter_plugin_sdk::{
        PixelBufferTextureBackendHandle, PixelBufferTextureFrameBackend, PixelUploadTask,
        PixelWriteTask, PluginError, Result as PluginResult, WgpuRenderTask,
        WgpuTextureBackendHandle, WgpuTextureFrameBackend,
    };
    use flutter_shell_core::{
        FlutterRustExternalTextureCallbacks, FlutterRustExternalTextureFrame,
    };
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use flutter_shell_core::{FlutterRustVulkanImage, FlutterRustVulkanPresentationCallbacks};
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use std::fs::File;
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use std::io::Write;
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use std::time::{Duration, Instant};

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    const ACQUIRE_BACKOFF_BASE: Duration = Duration::from_millis(500);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    const ACQUIRE_BACKOFF_MAX: Duration = Duration::from_secs(8);
    use tokio::sync::mpsc;

    /// Application-scoped wgpu/Vulkan ownership shared by every native view.
    pub struct GpuContext {
        // Keep both alive for the lifetime of the borrowed Vulkan handles.
        #[cfg_attr(target_os = "android", allow(dead_code))]
        instance: wgpu::Instance,
        #[cfg_attr(target_os = "android", allow(dead_code))]
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: flutter_gpu_queue::SharedQueue,
        gpu_thread: std::sync::OnceLock<std::thread::ThreadId>,
        upload_completion: Mutex<Option<UploadCompletion>>,
        #[cfg(target_os = "android")]
        android_hardware_buffers: bool,
    }

    struct UploadCompletion {
        sender: std::sync::mpsc::SyncSender<()>,
        worker: std::thread::JoinHandle<()>,
    }

    impl Drop for GpuContext {
        fn drop(&mut self) {
            // Retire mapping callbacks before the Vulkan instance and its
            // validation layer can be destroyed. Callbacks own only the slot
            // channel, so this worker can never become the context's last owner.
            if let Some(completion) = self.upload_completion.get_mut().take() {
                drop(completion.sender);
                let _ = completion.worker.join();
            }
        }
    }

    /// Borrowed Vulkan object values suitable only for an immediate C++ call.
    /// Their lifetime is tied to the [`GpuContext`] that supplied them.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct VulkanContextData {
        pub get_instance_proc_addr: usize,
        pub instance: usize,
        pub physical_device: usize,
        pub device: usize,
        pub queue: usize,
        pub queue_family_index: u32,
        pub instance_extensions: Vec<String>,
        pub device_extensions: Vec<String>,
    }

    /// Wgpu owns the instance, device, queue, and surface. The broker exposes
    /// Vulkan values only through [`Self::with_vulkan_context`], preventing a
    /// Rust reference from escaping the handoff into C++.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub struct GpuBroker {
        request_frame: Arc<dyn Fn() + Send + Sync>,
        context: std::sync::Arc<GpuContext>,
        // Swappable as a pair so `recreate_surface` can replace both without
        // moving (and thereby invalidating the address of) the `GpuBroker`
        // itself: C++ holds a raw pointer to it for the shell's lifetime via
        // `presentation_callbacks`'s `user_data`.
        presentable: parking_lot::RwLock<Presentable>,
        surface_state: Mutex<SurfaceState>,
        presentation_stats: Option<Mutex<PresentationStats>>,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    struct Presentable {
        surface: Option<wgpu::Surface<'static>>,
        // Retained both for the unsafe surface lifetime and so presentation
        // can notify winit immediately before the Vulkan WSI commit.
        window: std::sync::Arc<dyn winit::window::Window>,
    }

    /// Engine-owned triple-buffered texture storage shared by wgpu producers
    /// and Flutter's Impeller raster thread.
    #[derive(Clone)]
    pub struct WgpuTextureRing {
        inner: Arc<WgpuTextureRingInner>,
    }

    type FrameAvailableCallback = Arc<dyn Fn(i64) -> PluginResult<()> + Send + Sync>;

    struct WgpuTextureRingInner {
        context: Arc<GpuContext>,
        width: u32,
        height: u32,
        state: Mutex<TextureRingState>,
        available: Arc<AvailableSlots>,
        pending_clear: Mutex<Option<[f64; 4]>>,
        texture_id: AtomicI64,
        mark_frame_available: Mutex<Option<FrameAvailableCallback>>,
    }

    struct AvailableSlots {
        sender: Mutex<Option<mpsc::Sender<usize>>>,
        receiver: tokio::sync::Mutex<mpsc::Receiver<usize>>,
        shutdown: AtomicBool,
    }

    impl AvailableSlots {
        fn new(count: usize) -> Self {
            let (sender, receiver) = mpsc::channel(count);
            for index in 0..count {
                sender
                    .try_send(index)
                    .expect("new slot channel has capacity");
            }
            Self {
                sender: Mutex::new(Some(sender)),
                receiver: tokio::sync::Mutex::new(receiver),
                shutdown: AtomicBool::new(false),
            }
        }

        fn is_shutdown(&self) -> bool {
            self.shutdown.load(Ordering::Acquire)
        }

        fn try_take(&self) -> PluginResult<usize> {
            if self.is_shutdown() {
                return Err(PluginError::Shutdown);
            }
            let mut receiver = self.receiver.try_lock().map_err(|_| PluginError::Busy)?;
            match receiver.try_recv() {
                Ok(index) if !self.is_shutdown() => Ok(index),
                Ok(_) | Err(mpsc::error::TryRecvError::Disconnected) => Err(PluginError::Shutdown),
                Err(mpsc::error::TryRecvError::Empty) => Err(PluginError::Busy),
            }
        }

        async fn take(&self) -> PluginResult<usize> {
            let index = self
                .receiver
                .lock()
                .await
                .recv()
                .await
                .ok_or(PluginError::Shutdown)?;
            if self.is_shutdown() {
                Err(PluginError::Shutdown)
            } else {
                Ok(index)
            }
        }

        fn give_back(&self, index: usize) {
            if let Some(sender) = self.sender.lock().as_ref() {
                let _ = sender.try_send(index);
            }
        }

        fn shutdown(&self) {
            self.shutdown.store(true, Ordering::Release);
            self.sender.lock().take();
        }
    }

    struct TextureRingState {
        slots: Vec<TextureSlot>,
        ready: VecDeque<usize>,
        submitted: bool,
    }

    struct TextureSlot {
        texture: wgpu::Texture,
        view: wgpu::TextureView,
        image: ash::vk::Image,
        image_view: ash::vk::ImageView,
        sync: FrameSync,
        state: TextureSlotState,
        wait_for_flutter: bool,
        render_task: Option<WgpuRenderTask>,
        pixels: Option<Arc<Mutex<PixelStorage>>>,
        pixels_written: bool,
        upload_recycle: Arc<UploadRecycle>,
    }

    const UPLOAD_MAPPED: u8 = 1;
    const UPLOAD_RELEASED: u8 = 2;

    // Mapping callbacks may run inside queue.submit, while the ring is locked.
    // Keep the two-party recycle handshake independent of the ring mutex.
    struct UploadRecycle(AtomicU8);

    impl UploadRecycle {
        fn new() -> Self {
            Self(AtomicU8::new(UPLOAD_MAPPED))
        }

        fn begin(&self) {
            self.0.store(0, Ordering::Release);
        }

        fn mapped(&self) -> bool {
            self.0.fetch_or(UPLOAD_MAPPED, Ordering::AcqRel) == UPLOAD_RELEASED
        }

        fn released(&self) -> bool {
            self.0.fetch_or(UPLOAD_RELEASED, Ordering::AcqRel) & UPLOAD_MAPPED != 0
        }
    }

    struct PixelStorage {
        pixels: Vec<u8>,
        upload: Option<wgpu::Buffer>,
        upload_row_bytes: u32,
    }

    enum PixelWriter {
        Staged(PixelWriteTask),
        Direct(PixelUploadTask),
    }

    impl PixelStorage {
        fn create_upload(context: &GpuContext, size: u64) -> wgpu::Buffer {
            context.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Flutter Rust reusable pixel upload"),
                size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            })
        }

        fn write(
            &mut self,
            writer: PixelWriter,
            row_bytes: usize,
            context: &GpuContext,
        ) -> PluginResult<()> {
            match writer {
                PixelWriter::Staged(task) => {
                    task(&mut self.pixels, row_bytes);
                    if let Some(buffer) = &self.upload {
                        // Preserve the read/write slice contract. Mapped GPU
                        // memory only supports write-only access.
                        let mut mapped = buffer
                            .get_mapped_range_mut(..)
                            .expect("reserved upload is mapped");
                        if self.upload_row_bytes as usize == row_bytes {
                            mapped.copy_from_slice(&self.pixels);
                        } else {
                            for (y, row) in self.pixels.chunks_exact(row_bytes).enumerate() {
                                let offset = y * self.upload_row_bytes as usize;
                                mapped
                                    .slice(offset..offset + row_bytes)
                                    .copy_from_slice(row);
                            }
                        }
                    }
                }
                PixelWriter::Direct(task) => {
                    if self.upload.is_none() {
                        // Unaligned textures retain write_texture for legacy
                        // writers, but can opt into padded direct uploads.
                        context.enable_upload_completion().map_err(|error| {
                            eprintln!("Flutter Rust direct pixel upload unavailable: {error}");
                            PluginError::Unsupported
                        })?;
                        let height = self.pixels.len() / row_bytes;
                        self.upload = Some(Self::create_upload(
                            context,
                            u64::from(self.upload_row_bytes) * height as u64,
                        ));
                    }
                    let mut mapped = self
                        .upload
                        .as_ref()
                        .unwrap()
                        .get_mapped_range_mut(..)
                        .expect("reserved upload is mapped");
                    task(mapped.slice(..), self.upload_row_bytes as usize);
                }
            }
            Ok(())
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TextureSlotState {
        Available,
        Reserved,
        Ready,
        InFlutter,
    }

    const FRAME_RESERVED: u8 = 0;
    const FRAME_PRESENTED: u8 = 1;
    const FRAME_RETURNED: u8 = 2;
    const FRAME_WRITING: u8 = 3;

    // Restore the reservation even if a plugin's pixel writer unwinds.
    struct PixelWriteReservation<'a>(&'a AtomicU8);

    impl Drop for PixelWriteReservation<'_> {
        fn drop(&mut self) {
            self.0.store(FRAME_RESERVED, Ordering::Release);
        }
    }

    struct ReservedWgpuTextureFrame {
        ring: Arc<WgpuTextureRingInner>,
        slot: usize,
        state: AtomicU8,
    }

    struct ReservedPixelBufferTextureFrame {
        ring: Arc<WgpuTextureRingInner>,
        slot: usize,
        state: AtomicU8,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    struct PresentationStats {
        file: File,
        count: u64,
        /// Rust bridge submissions made this frame. record() adds the C++
        /// graphics-queue count and resets this after each presentation.
        submits_this_frame: u32,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    impl PresentationStats {
        fn create(path: PathBuf) -> Result<Self, String> {
            let file = File::create(&path).map_err(|error| {
                format!(
                    "failed to create presentation stats file {}: {error}",
                    path.display()
                )
            })?;
            Ok(Self {
                file,
                count: 0,
                submits_this_frame: 0,
            })
        }

        fn record(
            &mut self,
            width: u32,
            height: u32,
            timings: [u128; 4],
            image: FlutterRustVulkanImage,
        ) {
            self.count += 1;
            let rust_submits = self.submits_this_frame;
            let FlutterRustVulkanImage {
                cpp_submits,
                image_views,
                transients,
                ..
            } = image;
            let submits = u64::from(rust_submits) + cpp_submits;
            self.submits_this_frame = 0;
            let _ = writeln!(
                self.file,
                "{} {width} {height} {} {} {} {} submits={submits} rust_submits={rust_submits} cpp_submits={cpp_submits} image_views={image_views} transients={transients}",
                self.count, timings[0], timings[1], timings[2], timings[3]
            );
            let _ = self.file.flush();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[derive(Default)]
    struct SurfaceState {
        configuration: Option<wgpu::SurfaceConfiguration>,
        // Even a failed wgpu configure updates its API-side texture metadata.
        // Require a successful configure before acquiring from this surface again.
        configuration_needs_retry: bool,
        // Holds the acquired frame between `acquire_image` and `present_image`.
        // wgpu must not destroy the swapchain image while Impeller is drawing
        // into it through the raw handle handed to C++.
        pending_frame: Option<PendingFrame>,
        // Wgpu forbids reconfiguration while a SurfaceTexture is outstanding.
        // Resize events therefore replace this with the latest requested
        // configuration, which is applied at the next safe acquire boundary.
        deferred_configuration: Option<wgpu::SurfaceConfiguration>,
        // Synchronization objects are kept alive until the final wgpu
        // submission that consumed them has completed. A small bounded queue
        // preserves normal frame overlap without leaking one pair per frame.
        retired_frames: VecDeque<RetiredFrame>,
        // Set while the native surface behind `presentable` is known invalid
        // (e.g. Android destroyed the window on minimize) and cleared once
        // `GpuBroker::recreate_surface` has replaced it. Acquiring or
        // presenting during this window would touch a dead swapchain.
        suspended: bool,
        // `get_current_texture` can block the raster thread for wgpu's fixed
        // one-second frame timeout whenever the compositor is not releasing
        // swapchain images (a hidden / occluded / tab-grouped window). All
        // views share one raster thread, so every such view stalls every
        // other view for a second per frame. After a timeout, further
        // acquires fail fast until this deadline, which backs off
        // exponentially while the view stays stalled. Surface configure
        // timeouts use the same backoff.
        acquire_stalled_until: Option<Instant>,
        acquire_timeouts: u32,
        // Diagnostics: acquires skipped by the backoff since the last probe.
        acquire_skipped: u32,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    impl SurfaceState {
        fn configure_for_acquire(
            &mut self,
            width: u32,
            height: u32,
            configure: impl FnOnce(&mut Self, &wgpu::SurfaceConfiguration, &str) -> Option<()>,
        ) -> Option<()> {
            let matches_size = |config: &wgpu::SurfaceConfiguration| {
                config.width == width && config.height == height
            };
            let deferred_matches = self
                .deferred_configuration
                .as_ref()
                .is_some_and(matches_size);
            let size_matches = self.configuration.as_ref().is_some_and(matches_size);
            if self.configuration_needs_retry || !size_matches {
                let mut config = if deferred_matches {
                    self.deferred_configuration.clone()?
                } else {
                    self.configuration
                        .clone()
                        .or_else(|| self.deferred_configuration.clone())?
                };
                config.width = width;
                config.height = height;
                let reason = if self.configuration.is_none() {
                    "initial"
                } else if size_matches {
                    "retry"
                } else {
                    "resize"
                };
                configure(self, &config, reason)?;
                self.configuration = Some(config);
            }
            // Consume only the deferred request for this layer-tree size, and
            // only once the swapchain is ready. A newer resize stays pending.
            if deferred_matches {
                self.deferred_configuration = None;
            }
            Some(())
        }

        /// Makes acquires fail fast for a while, then runs `wake`.
        fn back_off_acquire(&mut self, wake: impl FnOnce() + Send + 'static) {
            let backoff = ACQUIRE_BACKOFF_BASE
                .saturating_mul(1 << self.acquire_timeouts.min(4))
                .min(ACQUIRE_BACKOFF_MAX);
            self.acquire_timeouts = self.acquire_timeouts.saturating_add(1);
            self.acquire_stalled_until = Some(Instant::now() + backoff);
            std::thread::spawn(move || {
                std::thread::sleep(backoff);
                wake();
            });
        }

        fn finish_configure(
            &mut self,
            error: Option<wgpu::Error>,
            config: &wgpu::SurfaceConfiguration,
            reason: &str,
            request_frame: &Arc<dyn Fn() + Send + Sync>,
        ) -> Option<()> {
            match error {
                None => {
                    self.configuration_needs_retry = false;
                    Some(())
                }
                Some(error) if is_surface_configure_timeout(&error) => {
                    self.configuration_needs_retry = true;
                    // A view whose first configure failed has nothing on
                    // screen and may be idle, so force a frame.
                    let request_frame = Arc::clone(request_frame);
                    self.back_off_acquire(move || request_frame());
                    eprintln!(
                        "Flutter Rust Vulkan surface configure ({reason}, {}x{}) found the GPU queue still busy; retrying (timeouts={})",
                        config.width, config.height, self.acquire_timeouts
                    );
                    None
                }
                Some(error) => panic!("wgpu error: {error}\n"),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn is_surface_configure_timeout(error: &wgpu::Error) -> bool {
        use wgpu::wgc::{error::ContextError, present::ConfigureSurfaceError};

        let wgpu::Error::Validation { source, .. } = error else {
            return false;
        };
        let Some(context) = source.downcast_ref::<ContextError>() else {
            return false;
        };
        context.fn_ident == "Surface::configure"
            && matches!(
                context.source.downcast_ref::<ConfigureSurfaceError>(),
                Some(ConfigureSurfaceError::GpuWaitTimeout)
            )
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    struct PendingFrame {
        texture: wgpu::SurfaceTexture,
        sync: FrameSync,
        acquire_us: u128,
        swapchain_us: u128,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    struct RetiredFrame {
        submission: wgpu::SubmissionIndex,
        sync: FrameSync,
    }

    #[derive(Debug, Clone, Copy)]
    struct FrameSync {
        acquire: ash::vk::Semaphore,
        render: ash::vk::Semaphore,
    }

    /// A Vulkan swapchain image borrowed from the broker's current frame.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub struct AcquiredImage {
        pub image: u64,
        pub format: u32,
        pub acquire_semaphore: u64,
        pub render_semaphore: u64,
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    fn vulkan_format(format: wgpu::TextureFormat) -> Option<ash::vk::Format> {
        use wgpu::TextureFormat::*;
        Some(match format {
            Bgra8Unorm => ash::vk::Format::B8G8R8A8_UNORM,
            Bgra8UnormSrgb => ash::vk::Format::B8G8R8A8_SRGB,
            Rgba8Unorm => ash::vk::Format::R8G8B8A8_UNORM,
            Rgba8UnormSrgb => ash::vk::Format::R8G8B8A8_SRGB,
            Rgba16Float => ash::vk::Format::R16G16B16A16_SFLOAT,
            _ => return None,
        })
    }

    // Static dispatch keeps the shared device setup independent of the host's
    // display ownership. Only Linux needs a winit surface for adapter choice.
    trait SurfaceSource {
        fn create_surface(
            self,
            instance: &wgpu::Instance,
        ) -> Result<Option<wgpu::Surface<'static>>, String>;
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    impl SurfaceSource for &Arc<dyn winit::window::Window> {
        fn create_surface(
            self,
            instance: &wgpu::Instance,
        ) -> Result<Option<wgpu::Surface<'static>>, String> {
            // The broker retains the window for at least as long as this
            // temporary surface and the device selected through it.
            let surface = unsafe {
                instance.create_surface_unsafe(
                    wgpu::SurfaceTargetUnsafe::from_display_and_window(self, self)
                        .map_err(|error| error.to_string())?,
                )
            }
            .map_err(|error| error.to_string())?;
            Ok(Some(surface))
        }
    }

    struct Headless;

    impl SurfaceSource for Headless {
        fn create_surface(
            self,
            _instance: &wgpu::Instance,
        ) -> Result<Option<wgpu::Surface<'static>>, String> {
            Ok(None)
        }
    }

    impl GpuContext {
        /// The shared wgpu device.
        pub fn device(&self) -> &wgpu::Device {
            &self.device
        }

        /// Adapter fingerprint for renderer feasibility evidence.
        pub fn adapter_info(&self) -> wgpu::AdapterInfo {
            self.adapter.get_info()
        }

        /// The lock-guarded shared queue.
        pub fn shared_queue(&self) -> &flutter_gpu_queue::SharedQueue {
            &self.queue
        }

        fn assert_gpu_thread(&self) {
            let current = std::thread::current().id();
            assert_eq!(
                *self.gpu_thread.get_or_init(|| current),
                current,
                "shared Vulkan queue operations must run on raster"
            );
        }

        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        fn new_for_window(
            window: &std::sync::Arc<dyn winit::window::Window>,
        ) -> Result<std::sync::Arc<Self>, String> {
            Self::create(window)
        }

        /// Creates a shared Vulkan device without taking ownership of a
        /// display surface. On Android, FlutterActivity owns presentation.
        pub fn headless() -> Result<Arc<Self>, String> {
            Self::create(Headless)
        }

        fn create<S: SurfaceSource>(source: S) -> Result<Arc<Self>, String> {
            let descriptor = wgpu::InstanceDescriptor {
                backends: wgpu::Backends::VULKAN,
                // Validation affects the shared Impeller Vulkan device too.
                // Opt in with WGPU_VALIDATION=1 and WGPU_DEBUG=1 when needed.
                flags: wgpu::InstanceFlags::empty().with_env(),
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            };
            #[cfg(target_os = "macos")]
            let instance = super::macos_vulkan::create_instance(&descriptor)?;
            #[cfg(not(target_os = "macos"))]
            let instance = wgpu::Instance::new(descriptor);
            let surface = source.create_surface(&instance)?;
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    force_fallback_adapter: false,
                    compatible_surface: surface.as_ref(),
                    apply_limit_buckets: false,
                }))
                .map_err(|error| format!("No present-capable Vulkan adapter is available. Install a Vulkan-capable GPU driver; the Rust shell requires Vulkan: {error}"))?;
            let device_descriptor = wgpu::DeviceDescriptor {
                label: Some("Flutter Rust Shell Vulkan device"),
                required_features: wgpu::Features::empty(),
                // `downlevel_defaults()` caps max_texture_dimension_2d at
                // 2048, smaller than common phone display heights (e.g.
                // 2408px); request whatever the adapter actually
                // supports for the full-screen surface instead. This was
                // latent on Linux, where monitor heights rarely exceed
                // 2048px, until Android surfaced it (see
                // flutter-rs-proggress.md milestone 2).
                required_limits: adapter.limits(),
                ..Default::default()
            };
            #[cfg(target_os = "android")]
            let (device, queue, android_hardware_buffers) = {
                // Impeller's Android capability check (capabilities_vk.cc)
                // hard-requires these device extensions for
                // AHardwareBuffer-backed texture interop; wgpu has no
                // concept of them since it never needs them itself, so the
                // safe `request_device` path never enables them and C++
                // rejects the device as unsuitable. `open_with_callback` is
                // wgpu-hal's supported escape hatch for injecting
                // extra Vulkan device extensions before creation.
                let open_device = {
                    let hal_adapter = unsafe { adapter.as_hal::<wgpu::hal::vulkan::Api>() }
                        .ok_or_else(|| "adapter is not a Vulkan adapter".to_owned())?;
                    // Enabling the extension does not enable its feature bit.
                    let mut ycbcr =
                        ash::vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
                    let mut features =
                        ash::vk::PhysicalDeviceFeatures2::default().push_next(&mut ycbcr);
                    unsafe {
                        hal_adapter
                            .shared_instance()
                            .raw_instance()
                            .get_physical_device_features2(
                                hal_adapter.raw_physical_device(),
                                &mut features,
                            );
                    }
                    let supports_ycbcr = ycbcr.sampler_ycbcr_conversion != 0;
                    let enabled_ycbcr = &mut ycbcr;
                    let opened = unsafe {
                        hal_adapter.open_with_callback(
                            device_descriptor.required_features,
                            &device_descriptor.required_limits,
                            &wgpu::MemoryHints::default(),
                            Some(Box::new(move |args| {
                                args.extensions
                                    .push(c"VK_ANDROID_external_memory_android_hardware_buffer");
                                args.extensions.push(c"VK_KHR_sampler_ycbcr_conversion");
                                args.extensions.push(c"VK_KHR_external_memory");
                                args.extensions.push(c"VK_EXT_queue_family_foreign");
                                args.extensions.push(c"VK_KHR_dedicated_allocation");
                                // This pinned HAL does not add YCbCr to its own
                                // device chain. The borrowed structure lives outside
                                // the callback through vkCreateDevice below.
                                *args.create_info = (*args.create_info).push_next(enabled_ycbcr);
                            })),
                        )
                    }
                    .map_err(|error| error.to_string())?;
                    (opened, supports_ycbcr)
                };
                let (device, queue) =
                    unsafe { adapter.create_device_from_hal(open_device.0, &device_descriptor) }
                        .map_err(|error| error.to_string())?;
                (device, queue, open_device.1)
            };
            #[cfg(not(target_os = "android"))]
            let (device, queue) = pollster::block_on(adapter.request_device(&device_descriptor))
                .map_err(|error| error.to_string())?;
            Ok(std::sync::Arc::new(Self {
                instance,
                adapter,
                device,
                queue: flutter_gpu_queue::SharedQueue::new(queue),
                gpu_thread: std::sync::OnceLock::new(),
                upload_completion: Mutex::new(None),
                #[cfg(target_os = "android")]
                android_hardware_buffers,
            }))
        }

        fn enable_upload_completion(&self) -> Result<(), String> {
            let mut completion = self.upload_completion.lock();
            if completion.is_none() {
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                let device = self.device.clone();
                let worker = std::thread::Builder::new()
                    .name("flutter-pixel-upload".to_owned())
                    .spawn(move || {
                        while receiver.recv().is_ok() {
                            // Polling retires copies and runs mapping callbacks;
                            // it never submits to the shared Vulkan queue. Keep
                            // waits off raster and wake producers even if Flutter
                            // stops rendering while an upload is in flight.
                            if let Err(error) = device.poll(wgpu::PollType::Wait {
                                submission_index: None,
                                timeout: None,
                            }) {
                                eprintln!("Flutter Rust pixel upload completion failed: {error}");
                                break;
                            }
                        }
                    })
                    .map_err(|error| format!("failed to start pixel upload completion: {error}"))?;
                *completion = Some(UploadCompletion { sender, worker });
            }
            Ok(())
        }

        /// Installs the engine mutex used for every shared queue submission.
        ///
        /// # Safety
        /// Hooks must remain valid until `clear_queue_lock` completes.
        pub unsafe fn install_queue_lock(&self, hooks: flutter_gpu_queue::QueueLockHooks) {
            unsafe { self.queue.install_lock_hooks(hooks) };
        }

        /// Removes the engine queue hooks before the engine context is released.
        pub fn clear_queue_lock(&self) {
            self.queue.clear_lock_hooks();
        }

        /// Calls `callback` while wgpu-hal guards keep the borrowed Vulkan
        /// device alive. The callback must copy values immediately and must
        /// not destroy or submit through the handles.
        pub fn with_vulkan_context<T>(
            &self,
            callback: impl FnOnce(VulkanContextData) -> T,
        ) -> Option<T> {
            // SAFETY: the broker retains wgpu ownership, and no HAL resource
            // is destroyed or submitted through this borrowed handle.
            let device = unsafe { self.device.as_hal::<wgpu::hal::vulkan::Api>() }?;
            let instance = device.shared_instance();
            Some(callback(VulkanContextData {
                get_instance_proc_addr: instance.entry().static_fn().get_instance_proc_addr
                    as usize,
                instance: instance.raw_instance().handle().as_raw() as usize,
                physical_device: device.raw_physical_device().as_raw() as usize,
                device: device.raw_device().handle().as_raw() as usize,
                queue: device.raw_queue().as_raw() as usize,
                queue_family_index: device.queue_family_index(),
                instance_extensions: instance
                    .extensions()
                    .iter()
                    .map(|extension| extension.to_string_lossy().into_owned())
                    .collect(),
                device_extensions: device
                    .enabled_device_extensions()
                    .iter()
                    .map(|extension| extension.to_string_lossy().into_owned())
                    .collect(),
            }))
        }

        /// Whether the Android device has enabled native YUV buffer sampling.
        #[cfg(target_os = "android")]
        pub fn supports_android_hardware_buffers(&self) -> bool {
            self.android_hardware_buffers
        }

        /// Creates external-texture storage on this shared device.
        pub fn create_texture_ring(
            self: &Arc<Self>,
            width: u32,
            height: u32,
        ) -> Result<Box<WgpuTextureRing>, String> {
            WgpuTextureRing::new(Arc::clone(self), width, height, false)
        }

        /// Creates a texture ring with reusable shell-owned CPU pixel buffers.
        pub fn create_pixel_buffer_texture_ring(
            self: &Arc<Self>,
            width: u32,
            height: u32,
        ) -> Result<Box<WgpuTextureRing>, String> {
            WgpuTextureRing::new(Arc::clone(self), width, height, true)
        }
    }

    impl WgpuTextureRing {
        fn new(
            context: std::sync::Arc<GpuContext>,
            width: u32,
            height: u32,
            allocate_pixels: bool,
        ) -> Result<Box<Self>, String> {
            if width == 0 || height == 0 {
                return Err("external texture dimensions must be nonzero".to_owned());
            }
            let mut slots = Vec::with_capacity(3);
            let pixel_bytes = (width as usize)
                .checked_mul(height as usize)
                .and_then(|size| size.checked_mul(4))
                .ok_or_else(|| "pixel-buffer dimensions overflow address space".to_owned())?;
            let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let upload_row_bytes = width
                .checked_mul(4)
                .and_then(|bytes| bytes.checked_add(alignment - 1))
                .map(|bytes| bytes / alignment * alignment)
                .ok_or_else(|| "pixel-buffer row stride overflow".to_owned())?;
            // Preserve the SDK's tight row layout. Explicit buffer copies need
            // aligned rows; write_texture handles all other widths unchanged.
            let mapped_upload = allocate_pixels
                && (u64::from(width) * 4)
                    .is_multiple_of(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT));
            if mapped_upload {
                context.enable_upload_completion()?;
            }
            for index in 0..3 {
                let texture = context.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Flutter Rust external texture slot"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST
                        // Headless tests verify uploaded texels by readback.
                        | if cfg!(test) { wgpu::TextureUsages::COPY_SRC } else { wgpu::TextureUsages::empty() },
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                // SAFETY: only the numeric borrowed handles escape these
                // guards. The slot retains both wgpu objects through every
                // callback and until the device is idle during drop.
                let image = unsafe {
                    texture
                        .as_hal::<wgpu::hal::vulkan::Api>()
                        .ok_or("wgpu texture is not Vulkan")?
                        .raw_handle()
                };
                let image_view = unsafe {
                    view.as_hal::<wgpu::hal::vulkan::Api>()
                        .ok_or("wgpu texture view is not Vulkan")?
                        .raw_handle()
                };
                let device = unsafe { context.device.as_hal::<wgpu::hal::vulkan::Api>() }
                    .ok_or("wgpu device is not Vulkan")?;
                let raw = device.raw_device();
                let acquire =
                    unsafe { raw.create_semaphore(&ash::vk::SemaphoreCreateInfo::default(), None) }
                        .map_err(|error| format!("failed to create acquire semaphore: {error}"))?;
                let render = match unsafe {
                    raw.create_semaphore(&ash::vk::SemaphoreCreateInfo::default(), None)
                } {
                    Ok(semaphore) => semaphore,
                    Err(error) => {
                        unsafe { raw.destroy_semaphore(acquire, None) };
                        return Err(format!("failed to create render semaphore: {error}"));
                    }
                };
                let pixels = if allocate_pixels {
                    let mut pixels = Vec::new();
                    pixels.try_reserve_exact(pixel_bytes).map_err(|error| {
                        format!("failed to allocate pixel-buffer slot: {error}")
                    })?;
                    pixels.resize(pixel_bytes, 0);
                    let upload = mapped_upload
                        .then(|| PixelStorage::create_upload(&context, pixel_bytes as u64));
                    Some(PixelStorage {
                        pixels,
                        upload,
                        upload_row_bytes,
                    })
                } else {
                    None
                };
                slots.push(TextureSlot {
                    texture,
                    view,
                    image,
                    image_view,
                    sync: FrameSync { acquire, render },
                    state: TextureSlotState::Available,
                    wait_for_flutter: false,
                    render_task: None,
                    pixels: pixels.map(|pixels| Arc::new(Mutex::new(pixels))),
                    pixels_written: false,
                    upload_recycle: Arc::new(UploadRecycle::new()),
                });
                debug_assert_eq!(slots.len(), index + 1);
            }
            Ok(Box::new(Self {
                inner: Arc::new(WgpuTextureRingInner {
                    context,
                    width,
                    height,
                    state: Mutex::new(TextureRingState {
                        slots,
                        ready: VecDeque::new(),
                        submitted: false,
                    }),
                    available: Arc::new(AvailableSlots::new(3)),
                    pending_clear: Mutex::new(None),
                    texture_id: AtomicI64::new(-1),
                    mark_frame_available: Mutex::new(None),
                }),
            }))
        }

        /// Connects this ring to the shell texture registry. This is private
        /// runtime plumbing; plugins receive only the SDK handle.
        pub fn set_registration(
            &self,
            texture_id: i64,
            mark_frame_available: impl Fn(i64) -> PluginResult<()> + Send + Sync + 'static,
        ) {
            self.inner.texture_id.store(texture_id, Ordering::Release);
            *self.inner.mark_frame_available.lock() = Some(Arc::new(mark_frame_available));
        }

        /// Stops frame production and wakes tasks waiting for a free slot.
        /// Existing Flutter frames remain alive until their release callback.
        pub fn shutdown(&self) {
            self.inner.mark_frame_available.lock().take();
            self.inner.available.shutdown();
        }

        /// Called on raster after texture unregister has released Impeller's
        /// frame. Reclaim GPU storage here even if plugins retain SDK frames;
        /// those handles subsequently report Shutdown and can drop anywhere.
        pub fn release_gpu_resources(&self) {
            self.inner.context.assert_gpu_thread();
            self.shutdown();
            let mut state = self.inner.state.lock();
            if state.slots.is_empty() {
                return;
            }
            if state.submitted {
                // Includes Impeller's final release; the queue lock keeps
                // Impeller's worker-thread submissions out of this wait.
                self.inner
                    .context
                    .queue
                    .wait_device_idle(&self.inner.context.device);
            }
            if let Some(device) =
                unsafe { self.inner.context.device.as_hal::<wgpu::hal::vulkan::Api>() }
            {
                for slot in state.slots.drain(..) {
                    unsafe {
                        device
                            .raw_device()
                            .destroy_semaphore(slot.sync.acquire, None);
                        device
                            .raw_device()
                            .destroy_semaphore(slot.sync.render, None);
                    }
                }
            }
            state.ready.clear();
        }

        /// Requests a solid-color frame. Rendering is deliberately deferred to
        /// Flutter's acquire callback so wgpu and Impeller never submit to the
        /// shared Vulkan queue concurrently.
        pub fn request_clear(&self, color: [f64; 4]) {
            *self.inner.pending_clear.lock() = Some(color);
        }

        fn render_pending_clear(&self) -> bool {
            let Some(color) = self.inner.pending_clear.lock().take() else {
                return false;
            };
            let Ok(index) = self.inner.try_reserve_slot() else {
                *self.inner.pending_clear.lock() = Some(color);
                return false;
            };
            let task: WgpuRenderTask = Box::new(move |_, encoder, view| {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Flutter Rust external texture clear"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: color[0],
                                g: color[1],
                                b: color[2],
                                a: color[3],
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            });
            self.inner.record(index, task).is_ok() && self.inner.publish(index, false).is_ok()
        }

        /// Returns callbacks whose user data is valid while this boxed ring
        /// remains alive.
        pub fn callbacks(&self) -> FlutterRustExternalTextureCallbacks {
            FlutterRustExternalTextureCallbacks {
                user_data: (self as *const Self).cast_mut().cast::<c_void>(),
                acquire_frame: Some(acquire_external_texture_frame),
                release_frame: Some(release_external_texture_frame),
            }
        }
    }

    impl WgpuTextureRingInner {
        fn is_shutdown(&self) -> bool {
            self.available.is_shutdown()
        }

        fn return_available(&self, index: usize) {
            self.available.give_back(index);
        }

        fn claim_slot(&self, index: usize) -> PluginResult<usize> {
            if self.is_shutdown() {
                return Err(PluginError::Shutdown);
            }
            let mut state = self.state.lock();
            let Some(slot) = state.slots.get_mut(index) else {
                return Err(PluginError::Shutdown);
            };
            if slot.state != TextureSlotState::Available {
                return Err(PluginError::Busy);
            }
            slot.state = TextureSlotState::Reserved;
            Ok(index)
        }

        fn try_reserve_slot(&self) -> PluginResult<usize> {
            if self.is_shutdown() {
                return Err(PluginError::Shutdown);
            }
            self.claim_slot(self.available.try_take()?)
        }

        async fn reserve_slot(&self) -> PluginResult<usize> {
            self.claim_slot(self.available.take().await?)
        }

        fn record(&self, index: usize, task: WgpuRenderTask) -> PluginResult<()> {
            let mut state = self.state.lock();
            let Some(slot) = state.slots.get_mut(index) else {
                return Err(PluginError::Shutdown);
            };
            if slot.state != TextureSlotState::Reserved
                || slot.render_task.is_some()
                || slot.pixels_written
            {
                return Err(PluginError::Busy);
            }
            slot.render_task = Some(task);
            Ok(())
        }

        fn write_pixels(&self, index: usize, task: PixelWriter) -> PluginResult<()> {
            let pixels = {
                let state = self.state.lock();
                let Some(slot) = state.slots.get(index) else {
                    return Err(PluginError::Shutdown);
                };
                if slot.state != TextureSlotState::Reserved
                    || slot.render_task.is_some()
                    || slot.pixels_written
                {
                    return Err(PluginError::Busy);
                }
                slot.pixels.clone().ok_or(PluginError::Busy)?
            };
            // Plugin work only holds this slot's storage lock. Raster can
            // acquire/release other slots, and teardown can detach the ring.
            pixels
                .lock()
                .write(task, self.width as usize * 4, &self.context)?;
            let mut state = self.state.lock();
            let Some(slot) = state.slots.get_mut(index) else {
                return Err(PluginError::Shutdown);
            };
            slot.pixels_written = true;
            Ok(())
        }

        fn publish(&self, index: usize, notify_flutter: bool) -> PluginResult<()> {
            if self.is_shutdown() {
                return Err(PluginError::Shutdown);
            }
            {
                let mut state = self.state.lock();
                let Some(slot) = state.slots.get_mut(index) else {
                    return Err(PluginError::Shutdown);
                };
                if slot.state != TextureSlotState::Reserved {
                    return Err(PluginError::Busy);
                }
                if slot.render_task.is_none() && !slot.pixels_written {
                    return Err(PluginError::NoFrame);
                }
                slot.state = TextureSlotState::Ready;
                state.ready.push_back(index);
            }
            if notify_flutter {
                let texture_id = self.texture_id.load(Ordering::Acquire);
                let mark = self.mark_frame_available.lock().clone();
                let Some(mark) = mark else {
                    self.return_ready_slot(index);
                    return Err(PluginError::Shutdown);
                };
                if let Err(error) = mark(texture_id) {
                    self.return_ready_slot(index);
                    return Err(error);
                }
            }
            Ok(())
        }

        fn return_ready_slot(&self, index: usize) {
            let should_send = {
                let mut state = self.state.lock();
                state.ready.retain(|ready| *ready != index);
                Self::discard_ready(&mut state, index)
            };
            if should_send {
                self.return_available(index);
            }
        }

        /// Makes every queued frame available again. The caller holds the
        /// ring lock; producers waiting for a slot wake up immediately.
        fn recycle_ready(&self, state: &mut TextureRingState) {
            for index in std::mem::take(&mut state.ready) {
                if Self::discard_ready(state, index) {
                    self.return_available(index);
                }
            }
        }

        fn discard_ready(state: &mut TextureRingState, index: usize) -> bool {
            let Some(slot) = state.slots.get_mut(index) else {
                return false;
            };
            if slot.state != TextureSlotState::Ready {
                return false;
            }
            slot.render_task = None;
            slot.pixels_written = false;
            slot.state = TextureSlotState::Available;
            true
        }

        fn return_reserved_slot(&self, index: usize) {
            let should_send = {
                let mut state = self.state.lock();
                let Some(slot) = state.slots.get_mut(index) else {
                    return;
                };
                if slot.state != TextureSlotState::Reserved {
                    return;
                }
                slot.render_task = None;
                slot.pixels_written = false;
                slot.state = TextureSlotState::Available;
                true
            };
            if should_send {
                self.return_available(index);
            }
        }
    }

    #[async_trait::async_trait]
    impl WgpuTextureBackendHandle for WgpuTextureRing {
        fn texture_id(&self) -> i64 {
            self.inner.texture_id.load(Ordering::Acquire)
        }

        fn try_next_frame(&self) -> PluginResult<Arc<dyn WgpuTextureFrameBackend>> {
            let slot = self.inner.try_reserve_slot()?;
            Ok(Arc::new(ReservedWgpuTextureFrame {
                ring: Arc::clone(&self.inner),
                slot,
                state: AtomicU8::new(FRAME_RESERVED),
            }))
        }

        async fn next_frame(&self) -> PluginResult<Arc<dyn WgpuTextureFrameBackend>> {
            let slot = self.inner.reserve_slot().await?;
            Ok(Arc::new(ReservedWgpuTextureFrame {
                ring: Arc::clone(&self.inner),
                slot,
                state: AtomicU8::new(FRAME_RESERVED),
            }))
        }
    }

    impl WgpuTextureFrameBackend for ReservedWgpuTextureFrame {
        fn render(&self, task: WgpuRenderTask) -> PluginResult<()> {
            if self.state.load(Ordering::Acquire) != FRAME_RESERVED {
                return Err(PluginError::Busy);
            }
            self.ring.record(self.slot, task)
        }

        fn present(&self) -> PluginResult<()> {
            self.state
                .compare_exchange(
                    FRAME_RESERVED,
                    FRAME_PRESENTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .map_err(|_| PluginError::Busy)?;
            match self.ring.publish(self.slot, true) {
                Ok(()) => Ok(()),
                Err(error) => {
                    self.ring.return_reserved_slot(self.slot);
                    self.state.store(FRAME_RETURNED, Ordering::Release);
                    Err(error)
                }
            }
        }
    }

    impl Drop for ReservedWgpuTextureFrame {
        fn drop(&mut self) {
            if self
                .state
                .compare_exchange(
                    FRAME_RESERVED,
                    FRAME_RETURNED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                self.ring.return_reserved_slot(self.slot);
            }
        }
    }

    #[async_trait::async_trait]
    impl PixelBufferTextureBackendHandle for WgpuTextureRing {
        fn texture_id(&self) -> i64 {
            self.inner.texture_id.load(Ordering::Acquire)
        }

        fn try_next_frame(&self) -> PluginResult<Arc<dyn PixelBufferTextureFrameBackend>> {
            let slot = self.inner.try_reserve_slot()?;
            Ok(Arc::new(ReservedPixelBufferTextureFrame {
                ring: Arc::clone(&self.inner),
                slot,
                state: AtomicU8::new(FRAME_RESERVED),
            }))
        }

        async fn next_frame(&self) -> PluginResult<Arc<dyn PixelBufferTextureFrameBackend>> {
            let slot = self.inner.reserve_slot().await?;
            Ok(Arc::new(ReservedPixelBufferTextureFrame {
                ring: Arc::clone(&self.inner),
                slot,
                state: AtomicU8::new(FRAME_RESERVED),
            }))
        }
    }

    impl ReservedPixelBufferTextureFrame {
        fn write(&self, task: PixelWriter) -> PluginResult<()> {
            self.state
                .compare_exchange(
                    FRAME_RESERVED,
                    FRAME_WRITING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .map_err(|_| PluginError::Busy)?;
            let _reservation = PixelWriteReservation(&self.state);
            self.ring.write_pixels(self.slot, task)
        }
    }

    impl PixelBufferTextureFrameBackend for ReservedPixelBufferTextureFrame {
        fn write_pixels(&self, task: PixelWriteTask) -> PluginResult<()> {
            self.write(PixelWriter::Staged(task))
        }

        fn write_pixels_direct(&self, task: PixelUploadTask) -> PluginResult<()> {
            self.write(PixelWriter::Direct(task))
        }

        fn present(&self) -> PluginResult<()> {
            self.state
                .compare_exchange(
                    FRAME_RESERVED,
                    FRAME_PRESENTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .map_err(|_| PluginError::Busy)?;
            match self.ring.publish(self.slot, true) {
                Ok(()) => Ok(()),
                Err(error) => {
                    self.ring.return_reserved_slot(self.slot);
                    self.state.store(FRAME_RETURNED, Ordering::Release);
                    Err(error)
                }
            }
        }
    }

    impl Drop for ReservedPixelBufferTextureFrame {
        fn drop(&mut self) {
            if self
                .state
                .compare_exchange(
                    FRAME_RESERVED,
                    FRAME_RETURNED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                self.ring.return_reserved_slot(self.slot);
            }
        }
    }

    impl Drop for WgpuTextureRingInner {
        fn drop(&mut self) {
            let Some(device) = (unsafe { self.context.device.as_hal::<wgpu::hal::vulkan::Api>() })
            else {
                return;
            };
            let state = self.state.get_mut();
            // Submitted rings are explicitly released on raster unregister.
            // Only never-submitted allocation/registration failures reach this
            // fallback with storage, and require no device-wide wait.
            assert!(
                state.slots.is_empty() || !state.submitted,
                "submitted texture ring must be released on raster"
            );
            for slot in &state.slots {
                unsafe {
                    device
                        .raw_device()
                        .destroy_semaphore(slot.sync.acquire, None);
                    device
                        .raw_device()
                        .destroy_semaphore(slot.sync.render, None);
                }
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    impl GpuBroker {
        /// Creates an engine-owned external texture ring on this application's
        /// shared wgpu device.
        pub fn create_texture_ring(
            &self,
            width: u32,
            height: u32,
        ) -> Result<Box<WgpuTextureRing>, String> {
            self.context.create_texture_ring(width, height)
        }

        /// Creates an external texture ring with reusable CPU pixel buffers.
        pub fn create_pixel_buffer_texture_ring(
            &self,
            width: u32,
            height: u32,
        ) -> Result<Box<WgpuTextureRing>, String> {
            self.context.create_pixel_buffer_texture_ring(width, height)
        }

        pub fn new(
            window: std::sync::Arc<dyn winit::window::Window>,
            presentation_stats_path: Option<PathBuf>,
            request_frame: impl Fn() + Send + Sync + 'static,
        ) -> Result<Self, String> {
            let context = GpuContext::new_for_window(&window)?;
            Self::from_context(context, window, presentation_stats_path, request_frame)
        }

        pub fn from_context(
            context: std::sync::Arc<GpuContext>,
            window: std::sync::Arc<dyn winit::window::Window>,
            presentation_stats_path: Option<PathBuf>,
            request_frame: impl Fn() + Send + Sync + 'static,
        ) -> Result<Self, String> {
            // SAFETY: the broker retains the window until after this surface
            // has been destroyed.
            let surface = unsafe {
                context.instance.create_surface_unsafe(
                    wgpu::SurfaceTargetUnsafe::from_display_and_window(&window, &window)
                        .map_err(|error| error.to_string())?,
                )
            }
            .map_err(|error| error.to_string())?;
            if surface
                .get_capabilities(&context.adapter)
                .formats
                .is_empty()
            {
                return Err("shared Vulkan adapter cannot present to this window".to_owned());
            }
            let presentation_stats = presentation_stats_path
                .map(PresentationStats::create)
                .transpose()?
                .map(Mutex::new);
            Ok(Self {
                context,
                request_frame: Arc::new(request_frame),
                presentable: parking_lot::RwLock::new(Presentable {
                    surface: Some(surface),
                    window,
                }),
                surface_state: Mutex::new(SurfaceState::default()),
                presentation_stats,
            })
        }

        pub fn shared_context(&self) -> std::sync::Arc<GpuContext> {
            std::sync::Arc::clone(&self.context)
        }

        /// Marks the current surface as unusable without destroying the
        /// broker. Android destroys the native window (and therefore the
        /// wgpu surface backed by it) when the activity is paused; further
        /// acquire/present calls in that window would touch a dead
        /// swapchain. Call [`Self::recreate_surface`] once a replacement
        /// window exists to resume presentation.
        pub fn suspend(&self) {
            self.surface_state.lock().suspended = true;
        }

        /// Replaces the broker's surface and window in place, keeping this
        /// `GpuBroker`'s address (and therefore every raw pointer C++ holds
        /// to it via `presentation_callbacks`) stable. Used to recover from
        /// Android's destroy/recreate window cycle without rebuilding the
        /// C++ shell or Vulkan device.
        pub fn recreate_surface(
            &self,
            window: std::sync::Arc<dyn winit::window::Window>,
        ) -> Result<(), String> {
            self.context.assert_gpu_thread();
            // SAFETY: the broker retains the window until after this surface
            // has been destroyed.
            let surface = unsafe {
                self.context.instance.create_surface_unsafe(
                    wgpu::SurfaceTargetUnsafe::from_display_and_window(&window, &window)
                        .map_err(|error| error.to_string())?,
                )
            }
            .map_err(|error| error.to_string())?;
            if surface
                .get_capabilities(&self.context.adapter)
                .formats
                .is_empty()
            {
                return Err("shared Vulkan adapter cannot present to this window".to_owned());
            }
            let mut state = self.surface_state.lock();
            self.destroy_all_frames(&mut state);
            state.configuration = None;
            state.configuration_needs_retry = false;
            state.deferred_configuration = None;
            let previous = std::mem::replace(
                &mut *self.presentable.write(),
                Presentable {
                    surface: Some(surface),
                    window,
                },
            );
            // `previous.window` stays alive until its surface is gone.
            self.drop_surface(previous.surface);
            state.suspended = false;
            Ok(())
        }

        /// Waits for the device to go idle, then destroys every outstanding
        /// frame-sync semaphore. Shared by `Drop` (full teardown) and
        /// `recreate_surface` (the old surface's in-flight frames can never
        /// be presented once the native window is gone).
        fn destroy_all_frames(&self, state: &mut SurfaceState) {
            if state.pending_frame.is_none() && state.retired_frames.is_empty() {
                return;
            }
            if !self.context.queue.wait_device_idle(&self.context.device) {
                return;
            }
            let Some(device) = (unsafe { self.context.device.as_hal::<wgpu::hal::vulkan::Api>() })
            else {
                return;
            };
            if let Some(pending) = state.pending_frame.take() {
                unsafe {
                    device
                        .raw_device()
                        .destroy_semaphore(pending.sync.acquire, None);
                    device
                        .raw_device()
                        .destroy_semaphore(pending.sync.render, None);
                }
            }
            for retired in state.retired_frames.drain(..) {
                unsafe {
                    device
                        .raw_device()
                        .destroy_semaphore(retired.sync.acquire, None);
                    device
                        .raw_device()
                        .destroy_semaphore(retired.sync.render, None);
                }
            }
        }

        /// Releases this view's swapchain on the raster thread, after Flutter
        /// has detached it. The host keeps the native window alive until this
        /// returns. Later broker destruction performs no Vulkan queue work.
        pub fn release_surface(&self) {
            self.context.assert_gpu_thread();
            let mut state = self.surface_state.lock();
            state.suspended = true;
            self.destroy_all_frames(&mut state);
            let surface = self.presentable.write().surface.take();
            self.drop_surface(surface);
            state.configuration = None;
            state.configuration_needs_retry = false;
            state.deferred_configuration = None;
        }

        /// Dropping a configured surface calls `vkDeviceWaitIdle`, which
        /// needs exclusive access to the queue that plugin threads share.
        fn drop_surface(&self, surface: Option<wgpu::Surface<'static>>) {
            let _queue = self.context.queue.lock();
            drop(surface);
        }

        fn create_frame_sync(&self) -> Option<FrameSync> {
            // SAFETY: the HAL guard keeps wgpu's device alive while the raw
            // Vulkan calls create objects owned by this broker.
            let device = unsafe { self.context.device.as_hal::<wgpu::hal::vulkan::Api>() }?;
            let raw = device.raw_device();
            let acquire = unsafe {
                raw.create_semaphore(&ash::vk::SemaphoreCreateInfo::default(), None)
                    .ok()?
            };
            let render = match unsafe {
                raw.create_semaphore(&ash::vk::SemaphoreCreateInfo::default(), None)
            } {
                Ok(semaphore) => semaphore,
                Err(_) => {
                    unsafe { raw.destroy_semaphore(acquire, None) };
                    return None;
                }
            };
            Some(FrameSync { acquire, render })
        }

        fn destroy_frame_sync(&self, sync: FrameSync) {
            // SAFETY: callers wait for the submission that consumed both
            // semaphores before destroying them.
            let Some(device) = (unsafe { self.context.device.as_hal::<wgpu::hal::vulkan::Api>() })
            else {
                return;
            };
            unsafe {
                device.raw_device().destroy_semaphore(sync.acquire, None);
                device.raw_device().destroy_semaphore(sync.render, None);
            }
        }

        fn wait_and_destroy(&self, retired: RetiredFrame) -> bool {
            if self
                .context
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(retired.submission),
                    timeout: None,
                })
                .is_err()
            {
                return false;
            }
            self.destroy_frame_sync(retired.sync);
            true
        }

        /// Routes every shared-queue operation through the engine's queue
        /// mutex. Call once the C++ shell exists.
        ///
        /// # Safety
        /// The hooks must stay valid until [`Self::clear_queue_lock`].
        pub unsafe fn install_queue_lock(&self, hooks: flutter_gpu_queue::QueueLockHooks) {
            // SAFETY: forwarded caller contract.
            unsafe { self.context.queue.install_lock_hooks(hooks) };
        }

        /// Stops using the engine's queue mutex. Call before the C++ shell is
        /// destroyed.
        pub fn clear_queue_lock(&self) {
            self.context.queue.clear_lock_hooks();
        }

        /// Borrows this broker's shared Vulkan device for an engine handoff.
        pub fn with_vulkan_context<T>(
            &self,
            callback: impl FnOnce(VulkanContextData) -> T,
        ) -> Option<T> {
            self.context.with_vulkan_context(callback)
        }

        /// Configure the Rust-owned surface after winit reports a non-zero
        /// physical size. Acquisition/presentation stays in this broker.
        pub fn configure(&self, width: u32, height: u32) -> Result<(), String> {
            if width == 0 || height == 0 {
                return Ok(());
            }
            let mut state = self.surface_state.lock();
            let presentable = self.presentable.read();
            // Compositor events may already be queued when raster detaches a
            // view. Ignore them while winit awaits the release acknowledgment.
            let Some(surface) = presentable.surface.as_ref() else {
                return Ok(());
            };
            let capabilities = surface.get_capabilities(&self.context.adapter);
            // Impeller's Vulkan backend only recognizes these two swapchain
            // formats (see VkFormatToImpellerFormat); sRGB and other variants
            // the surface may prefer are rejected at frame-acquire time.
            let format = [
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureFormat::Rgba8Unorm,
            ]
            .into_iter()
            .find(|format| capabilities.formats.contains(format))
            .ok_or_else(|| "Vulkan surface has no format Impeller supports".to_owned())?;
            let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
            let adapter = self.context.adapter.get_info();
            // Keep in sync with the Intel HD 530 owned-target workaround in
            // gpu_surface_vulkan_impeller.cc. Other adapters render directly.
            if cfg!(target_os = "windows") && adapter.vendor == 0x8086 && adapter.device == 0x1912 {
                usage |= wgpu::TextureUsages::COPY_DST;
                if !capabilities.usages.contains(usage) {
                    return Err(
                        "Intel HD 530 Vulkan workaround requires swapchain COPY_DST support".into(),
                    );
                }
            }
            let configuration = wgpu::SurfaceConfiguration {
                usage,
                format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width,
                height,
                present_mode: wgpu::PresentMode::Fifo,
                alpha_mode: capabilities.alpha_modes[0],
                view_formats: vec![],
                desired_maximum_frame_latency: 2,
            };
            // Initial configuration and resize are applied at the next
            // acquire boundary. This coalesces compositor resize bursts and
            // prevents repeated configure calls between presentation and
            // wgpu's retirement of its internal WSI acquire fence.
            // All views share one Vulkan queue with Impeller. Even the first
            // configure must run on raster, where both APIs submit serially.
            state.deferred_configuration = Some(configuration);
            Ok(())
        }

        fn try_configure_surface(
            &self,
            state: &mut SurfaceState,
            surface: &wgpu::Surface<'_>,
            configuration: &wgpu::SurfaceConfiguration,
            reason: &str,
        ) -> Option<()> {
            let device = &self.context.device;
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            {
                // Plugin threads submit to this queue too. A submission made
                // while configure waits for the queue to drain makes wgpu
                // report GpuWaitTimeout, and the wait-idle that configure
                // performs needs exclusive queue access. configure also runs
                // completed wgpu callbacks before returning; the lock lets
                // this thread take it again if they use the queue.
                //
                // wgpu drops those callbacks without running them when it
                // returns GpuWaitTimeout, so the retry below is only a last
                // resort and must not be relied on to replace this lock.
                let _queue = self.context.queue.lock();
                surface.configure(device, configuration);
            }
            // On native wgpu, popping the scope returns a synchronously ready result.
            state.finish_configure(
                pollster::block_on(scope.pop()),
                configuration,
                reason,
                &self.request_frame,
            )
        }

        /// Acquires the next swapchain image for Impeller to draw into.
        ///
        /// The returned handle stays valid until [`Self::present_image`] is
        /// called; the broker keeps the underlying `SurfaceTexture` alive in
        /// the meantime. Only one frame may be in flight at a time.
        pub fn acquire_image(
            &self,
            requested_width: u32,
            requested_height: u32,
        ) -> Option<AcquiredImage> {
            let started = self.presentation_stats.as_ref().map(|_| Instant::now());
            self.context.assert_gpu_thread();
            let mut state = self.surface_state.lock();
            if state.suspended || state.pending_frame.is_some() {
                eprintln!(
                    "Flutter Rust Vulkan acquire skipped: suspended={}, pending_frame={}",
                    state.suspended,
                    state.pending_frame.is_some()
                );
                return None;
            }
            if let Some(until) = state.acquire_stalled_until {
                if Instant::now() < until {
                    state.acquire_skipped += 1;
                    return None;
                }
                // Backoff elapsed: probe the swapchain again below.
                state.acquire_stalled_until = None;
            }
            let presentable = self.presentable.read();
            let surface = presentable.surface.as_ref()?;
            // The dimensions Flutter passes here belong to the layer tree that
            // Impeller is about to render. A newer winit resize may already be
            // queued, but applying that newer size would combine a swapchain
            // color image with depth/stencil attachments from this older
            // layer-tree generation. Configure this acquire to the requested
            // generation and retain a newer deferred size for the next frame.
            state.configure_for_acquire(
                requested_width,
                requested_height,
                |state, configuration, reason| {
                    while let Some(retired) = state.retired_frames.pop_front() {
                        if !self.wait_and_destroy(retired) {
                            return None;
                        }
                    }
                    self.try_configure_surface(state, surface, configuration, reason)
                },
            )?;
            // Three pairs cover the configured two-frame surface latency plus
            // the frame being acquired. Recycle the oldest pair only after its
            // consuming submission has completed.
            if state.retired_frames.len() >= 3 {
                let retired = state.retired_frames.pop_front()?;
                if !self.wait_and_destroy(retired) {
                    return None;
                }
            }
            let configuration = state.configuration.clone()?;
            let format = configuration.format;
            let vk_format = vulkan_format(format)?;
            let swapchain_started = started.map(|_| Instant::now());
            let probe_started = Instant::now();
            let skipped = std::mem::take(&mut state.acquire_skipped);
            let mut status = surface.get_current_texture();
            if matches!(status, wgpu::CurrentSurfaceTexture::Outdated) {
                self.try_configure_surface(&mut state, surface, &configuration, "outdated")?;
                status = surface.get_current_texture();
            }
            let (surface_texture, suboptimal) = match status {
                wgpu::CurrentSurfaceTexture::Success(texture) => (texture, false),
                wgpu::CurrentSurfaceTexture::Suboptimal(texture) => (texture, true),
                status => {
                    if matches!(status, wgpu::CurrentSurfaceTexture::Timeout) {
                        // Only wake this window. A stalled window can stay
                        // stalled indefinitely, and a forced frame would
                        // repaint every view on each retry.
                        let window = Arc::clone(&presentable.window);
                        state.back_off_acquire(move || window.request_redraw());
                    }
                    eprintln!(
                        "Flutter Rust Vulkan acquire ({requested_width}x{requested_height}): {status:?} after {} ms, timeouts={}, frames skipped by backoff={skipped}",
                        probe_started.elapsed().as_millis(),
                        state.acquire_timeouts
                    );
                    return None;
                }
            };
            let probe_ms = probe_started.elapsed().as_millis();
            if probe_ms > 100 || state.acquire_timeouts > 0 {
                eprintln!(
                    "Flutter Rust Vulkan acquire ({requested_width}x{requested_height}) ok after {probe_ms} ms, prior timeouts={}, frames skipped by backoff={skipped}",
                    state.acquire_timeouts
                );
            }
            state.acquire_timeouts = 0;
            let swapchain_us = swapchain_started.map_or(0, |t| t.elapsed().as_micros());
            if surface_texture.texture.width() != requested_width
                || surface_texture.texture.height() != requested_height
            {
                eprintln!(
                    "Flutter Rust Vulkan acquire size mismatch: requested {requested_width}x{requested_height}, received {}x{}",
                    surface_texture.texture.width(),
                    surface_texture.texture.height()
                );
                return None;
            }
            if suboptimal && state.deferred_configuration.is_none() {
                state.deferred_configuration = Some(configuration);
            }
            // SAFETY: the returned guard is dropped immediately after copying
            // the raw handle; the image itself outlives it in `pending_frame`.
            let image = unsafe {
                let guard = surface_texture.texture.as_hal::<wgpu::hal::vulkan::Api>()?;
                guard.raw_handle()
            };
            let sync = self.create_frame_sync()?;
            // Register a real wgpu write to the acquired image before handing
            // its raw handle to Impeller. This makes wgpu's submission wait on
            // the swapchain acquire semaphore and marks the texture initialized;
            // otherwise Queue::present clears the image because Impeller's raw
            // Vulkan commands are invisible to wgpu's resource tracker.
            let view = surface_texture
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder =
                self.context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Flutter Rust Shell acquire barrier"),
                    });
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Flutter Rust Shell acquire barrier"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
            // Make the acquire-complete semaphore part of the same wgpu
            // submission that consumes the swapchain's private acquire
            // semaphore. Impeller waits on this before its first image use.
            if self
                .context
                .queue
                .submit_with_semaphores(&[], &[sync.acquire], [encoder.finish()])
                .is_none()
            {
                self.destroy_frame_sync(sync);
                return None;
            }
            if let Some(stats) = &self.presentation_stats {
                stats.lock().submits_this_frame += 1;
            }
            state.pending_frame = Some(PendingFrame {
                texture: surface_texture,
                sync,
                acquire_us: started.map_or(0, |t| t.elapsed().as_micros()),
                swapchain_us,
            });
            Some(AcquiredImage {
                image: image.as_raw(),
                format: vk_format.as_raw() as u32,
                acquire_semaphore: sync.acquire.as_raw(),
                render_semaphore: sync.render.as_raw(),
            })
        }

        /// Presents the frame most recently returned by [`Self::acquire_image`].
        ///
        pub fn present_image(&self, image: FlutterRustVulkanImage) -> bool {
            let started = self.presentation_stats.as_ref().map(|_| Instant::now());
            self.context.assert_gpu_thread();
            let mut state = self.surface_state.lock();
            let Some(pending) = state.pending_frame.take() else {
                return false;
            };
            if state.suspended {
                // The native surface this frame was acquired against is
                // already gone (e.g. Android destroyed the window before
                // Impeller finished this frame); presenting would touch a
                // dead swapchain. Drop the frame instead of submitting it.
                self.context.queue.wait_device_idle(&self.context.device);
                self.destroy_frame_sync(pending.sync);
                return false;
            }
            // Impeller signals `render` after its final layout transition. Make
            // a real wgpu submission wait on it and touch the surface texture,
            // so wgpu's own presentation semaphore is signalled only after all
            // Impeller work is complete.
            let view = pending
                .texture
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder =
                self.context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Flutter Rust Shell present handoff"),
                    });
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Flutter Rust Shell present handoff"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
            let Some(submission) = self.context.queue.submit_with_semaphores(
                &[flutter_gpu_queue::WaitSemaphore {
                    semaphore: pending.sync.render,
                    stage: ash::vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                }],
                &[],
                [encoder.finish()],
            ) else {
                // Impeller may still be using the semaphores from acquisition.
                if self.context.queue.wait_device_idle(&self.context.device) {
                    self.destroy_frame_sync(pending.sync);
                }
                return false;
            };
            if let Some(stats) = &self.presentation_stats {
                stats.lock().submits_this_frame += 1;
            }
            // Wayland frame callbacks must only be armed when a surface commit
            // is guaranteed. Doing this at the earlier vsync pulse can freeze
            // redraw delivery when Flutter requested a secondary vsync that
            // intentionally produced no frame.
            // On macOS winit's pre_present_notify is a no-op, but AppKit's
            // backend still forwards it synchronously to the main thread.
            // Raster holds `surface_state` here while the main thread can be
            // waiting for that lock in `configure` during a resize, so the
            // call would deadlock. Skip it there.
            #[cfg(not(target_os = "macos"))]
            self.presentable.read().window.pre_present_notify();
            let present_started = started.map(|_| Instant::now());
            self.context.queue.present(pending.texture);
            let present_us = present_started.map_or(0, |t| t.elapsed().as_micros());
            if let (Some(stats), Some(configuration)) =
                (&self.presentation_stats, &state.configuration)
            {
                stats.lock().record(
                    configuration.width,
                    configuration.height,
                    [
                        pending.acquire_us,
                        pending.swapchain_us,
                        started.map_or(0, |t| t.elapsed().as_micros()),
                        present_us,
                    ],
                    image,
                );
            }
            state.retired_frames.push_back(RetiredFrame {
                submission,
                sync: pending.sync,
            });
            true
        }

        /// A presentation callback table whose `user_data` is this broker's
        /// address. The broker must outlive every use of the returned table.
        /// Ends any acquire backoff so the next frame probes the swapchain
        /// immediately. Call when the compositor signals the view is likely
        /// visible again (e.g. it gained focus).
        pub fn wake_acquire(&self) {
            let mut state = self.surface_state.lock();
            state.acquire_stalled_until = None;
            state.acquire_timeouts = 0;
        }

        pub fn presentation_callbacks(&self) -> FlutterRustVulkanPresentationCallbacks {
            FlutterRustVulkanPresentationCallbacks {
                presentation_mode: 0,
                user_data: (self as *const Self).cast_mut().cast::<c_void>(),
                acquire_image: Some(acquire_image_callback),
                present_image: Some(present_image_callback),
                release_surface: Some(release_surface_callback),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    impl Drop for GpuBroker {
        fn drop(&mut self) {
            // Drop can run on winit. Only an unconfigured startup failure or
            // a broker already released by raster may reach it; never hide a
            // missing lifecycle handoff behind an unsynchronized device wait.
            let state = self.surface_state.get_mut();
            assert!(
                state.configuration.is_none()
                    && state.pending_frame.is_none()
                    && state.retired_frames.is_empty(),
                "configured surface must be released on raster before broker destruction"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    extern "C" fn release_surface_callback(user_data: *mut c_void) {
        // SAFETY: the host retains the broker until raster release completes.
        let broker = unsafe { &*user_data.cast::<GpuBroker>() };
        broker.release_surface();
    }

    extern "C" fn acquire_external_texture_frame(
        user_data: *mut c_void,
        _requested_width: u32,
        _requested_height: u32,
        out_frame: *mut FlutterRustExternalTextureFrame,
    ) -> i32 {
        if user_data.is_null() || out_frame.is_null() {
            return 0;
        }
        // SAFETY: callbacks() points at a boxed ring retained by the host, and
        // the C++ bridge supplies a writable output for this call.
        let ring = unsafe { &*user_data.cast::<WgpuTextureRing>() };
        ring.inner.context.assert_gpu_thread();
        let has_ready = !ring.inner.state.lock().ready.is_empty();
        if !has_ready {
            ring.render_pending_clear();
        }
        let mut state = ring.inner.state.lock();
        let Some(index) = state.ready.pop_back() else {
            return 0;
        };
        // Flutter shows only the newest frame, and coalesces frame notices,
        // so it would never come back for older queued frames. Recycle them
        // now; otherwise the producer owns no slot and nothing paints again.
        ring.inner.recycle_ready(&mut state);
        let slot = &mut state.slots[index];
        if slot.state != TextureSlotState::Ready {
            return 0;
        }
        let task = slot.render_task.take();
        if task.is_none() && !slot.pixels_written {
            slot.state = TextureSlotState::Available;
            drop(state);
            ring.inner.return_available(index);
            return 0;
        }
        let mut encoder =
            ring.inner
                .context
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("Flutter Rust external texture producer"),
                });
        let mut upload = None;
        if let Some(task) = task {
            task(&ring.inner.context.device, &mut encoder, &slot.view);
        } else {
            let destination = wgpu::TexelCopyTextureInfo {
                texture: &slot.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            };
            let layout = wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(ring.inner.width * 4),
                rows_per_image: Some(ring.inner.height),
            };
            let extent = wgpu::Extent3d {
                width: ring.inner.width,
                height: ring.inner.height,
                depth_or_array_layers: 1,
            };
            let pixels = slot
                .pixels
                .as_ref()
                .expect("pixel frame has storage")
                .lock();
            match &pixels.upload {
                None => {
                    ring.inner.context.queue.write_texture(
                        destination,
                        &pixels.pixels,
                        layout,
                        extent,
                    );
                }
                Some(buffer) => {
                    buffer.unmap();
                    slot.upload_recycle.begin();
                    encoder.copy_buffer_to_texture(
                        wgpu::TexelCopyBufferInfo {
                            buffer,
                            layout: wgpu::TexelCopyBufferLayout {
                                bytes_per_row: Some(pixels.upload_row_bytes),
                                ..layout
                            },
                        },
                        destination,
                        extent,
                    );
                    upload = Some((buffer.clone(), Arc::clone(&slot.upload_recycle)));
                }
            }
            slot.pixels_written = false;
        }
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &slot.texture,
                selector: None,
                state: wgpu::TextureUses::RESOURCE,
            }),
        );
        let wait_for_flutter = slot.wait_for_flutter;
        let waits = [flutter_gpu_queue::WaitSemaphore {
            semaphore: slot.sync.render,
            stage: ash::vk::PipelineStageFlags::ALL_COMMANDS,
        }];
        if ring
            .inner
            .context
            .queue
            .submit_with_semaphores(
                if wait_for_flutter { &waits } else { &[] },
                &[slot.sync.acquire],
                [encoder.finish()],
            )
            .is_none()
        {
            // A failed native queue handoff cannot safely recycle an unmapped
            // upload or its binary semaphores. Wake producers with Shutdown.
            ring.inner.available.shutdown();
            drop(state);
            return 0;
        }
        slot.wait_for_flutter = false;
        slot.state = TextureSlotState::InFlutter;
        let frame = FlutterRustExternalTextureFrame {
            image: slot.image.as_raw(),
            image_view: slot.image_view.as_raw(),
            format: ash::vk::Format::R8G8B8A8_UNORM.as_raw() as u32,
            width: ring.inner.width,
            height: ring.inner.height,
            acquire_semaphore: slot.sync.acquire.as_raw(),
            render_semaphore: slot.sync.render.as_raw(),
            hardware_buffer: 0,
            frame_token: 0,
            crop: [0; 4],
        };
        unsafe { *out_frame = frame };
        state.submitted = true;
        drop(state);
        if let Some((buffer, recycle)) = upload {
            let available = Arc::clone(&ring.inner.available);
            buffer.map_async(wgpu::MapMode::Write, .., move |result| match result {
                Ok(()) if recycle.mapped() => available.give_back(index),
                Ok(()) => {}
                Err(error) => {
                    eprintln!("Flutter Rust pixel upload remap failed: {error}");
                    available.shutdown();
                }
            });
            if let Some(completion) = ring.inner.context.upload_completion.lock().as_ref() {
                match completion.sender.try_send(()) {
                    Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => {}
                    Err(std::sync::mpsc::TrySendError::Disconnected(())) => {
                        ring.inner.available.shutdown();
                    }
                }
            }
        }
        1
    }

    extern "C" fn release_external_texture_frame(
        user_data: *mut c_void,
        frame: FlutterRustExternalTextureFrame,
    ) {
        if user_data.is_null() {
            return;
        }
        // SAFETY: see acquire_external_texture_frame.
        let ring = unsafe { &*user_data.cast::<WgpuTextureRing>() };
        let mut state = ring.inner.state.lock();
        let Some((index, slot)) = state
            .slots
            .iter_mut()
            .enumerate()
            .find(|(_, slot)| slot.image.as_raw() == frame.image)
        else {
            return;
        };
        if slot.state == TextureSlotState::InFlutter {
            slot.state = TextureSlotState::Available;
            slot.wait_for_flutter = true;
            let reusable = slot.upload_recycle.released();
            drop(state);
            if reusable {
                ring.inner.return_available(index);
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    extern "C" fn acquire_image_callback(
        user_data: *mut c_void,
        width: u32,
        height: u32,
        out_image: *mut FlutterRustVulkanImage,
    ) -> i32 {
        // SAFETY: presentation_callbacks() sets user_data to a GpuBroker
        // address that outlives every call through this callback table.
        let broker = unsafe { &*user_data.cast::<GpuBroker>() };
        match broker.acquire_image(width, height) {
            Some(image) => {
                // SAFETY: the C++ caller supplies a valid output pointer for
                // the duration of this call.
                unsafe {
                    *out_image = FlutterRustVulkanImage {
                        ui_frame_number: 0,
                        image: image.image,
                        format: image.format,
                        acquire_semaphore: image.acquire_semaphore,
                        render_semaphore: image.render_semaphore,
                        cpp_submits: 0,
                        image_views: 0,
                        transients: 0,
                    };
                }
                1
            }
            None => 0,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    extern "C" fn present_image_callback(
        user_data: *mut c_void,
        image: FlutterRustVulkanImage,
    ) -> i32 {
        // SAFETY: see acquire_image_callback.
        let broker = unsafe { &*user_data.cast::<GpuBroker>() };
        i32::from(broker.present_image(image))
    }

    #[cfg(test)]
    mod tests {
        include!("../tests/unit/vulkan.rs");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub use vulkan::GpuBroker;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
pub use vulkan::{GpuContext, VulkanContextData, WgpuTextureRing};

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
mod offscreen;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android"
))]
pub use offscreen::{OffscreenBroker, OffscreenFrame, OffscreenReadback};
