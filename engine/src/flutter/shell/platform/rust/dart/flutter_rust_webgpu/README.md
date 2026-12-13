# Browser WebGPU textures

Add `flutter_rust_webgpu` as a path dependency from `dart/flutter_rust_webgpu` in
the Rust-shell source SDK. From the app directory, launch Chrome with:

```sh
rlutter --flutter-root /path/to/stock/flutter run -d chrome
rlutter --flutter-root /path/to/stock/flutter run -d chrome -- --wasm --web-port=8080
```

Use a Flutter SDK with matching framework and Web SDK artifacts (verified
with stock Flutter 3.50.0-0.4.pre). The browser run delegates to Flutter, which
also supports `-d edge` where available and `-d web-server` for opening the URL
in a browser yourself. The app needs the standard Flutter `web/` directory
and supplies its own JavaScript or Rust/Wasm module;
no native Rust runner is needed in the browser. `flutter build web` packages the
app for deployment.

Create a `WebGpuTextureController` with the producer's browser `GPUDevice`, then
put a `WebGpuTextureView` in your widget tree with bounded dimensions:

```dart
final controller = WebGpuTextureController(device: producerDevice);

// In build():
SizedBox(
  width: 640,
  height: 360,
  child: WebGpuTextureView(
    controller: controller,
    onReady: () => controller.present(renderFrame()),
  ),
)
```

Here `producerDevice` and the value returned by `renderFrame()` are JS interop
`JSObject`s. For Rust `wgpu` using its `webgpu` feature and `BrowserWebGpu`
backend, export these JavaScript handles from your `wasm-bindgen` module:

```rust
// In the module's wasm-bindgen exports, expose the handles as JsValue.
fn browser_device(device: &wgpu::Device) -> wasm_bindgen::JsValue {
    device.as_webgpu().expect("browser WebGPU device").clone().into()
}

fn browser_texture(texture: &wgpu::Texture) -> wasm_bindgen::JsValue {
    texture.as_webgpu().expect("browser WebGPU texture").clone().into()
}
```

Create the texture on that same device, with `COPY_SRC` in addition to the usage
required by your producer (for example `RENDER_ATTACHMENT`). Use a single-layer,
single-sample 2D `Rgba8Unorm` or `Bgra8Unorm` texture. Submit the producer's
commands before calling `controller.present(texture)` for each frame. The copy
is submitted to the same queue, so the producer can reuse the texture on a later
submission without waiting on the CPU. The canvas resizes to match each source
texture. Use `premultipliedAlpha: true` for textures with premultiplied alpha.

WebGPU requires a supported browser and a secure context (HTTPS or localhost).
Create the device before mounting the view so you can show a fallback if the
browser cannot provide a device. On device loss, recreate the producer resources
and pass a new controller to the view. Keep the producer in the same window as
the view; device and texture handles cannot be transferred from a worker.

Presentation uses one GPU texture-to-texture copy and the browser's HTML
platform-view composition. Flutter scene screenshots and image filters cannot
sample the canvas pixels. Flutter's native `Texture` widget is a separate API.
