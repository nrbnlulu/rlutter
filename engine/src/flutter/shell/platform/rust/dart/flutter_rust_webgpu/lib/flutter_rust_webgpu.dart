// Copyright 2026 The Flutter Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

import 'dart:js_interop';

import 'package:flutter/rendering.dart' show PlatformViewHitTestBehavior;
import 'package:flutter/widgets.dart';
import 'package:web/web.dart' as web;

/// Presents textures from a browser WebGPU device in a [WebGpuTextureView].
///
/// The device and textures are owned by the producer. For Rust/Wasm using wgpu's
/// browser backend, pass the browser handles from `Device::as_webgpu()` and
/// `Texture::as_webgpu()` across JS interop in the same window.
class WebGpuTextureController {
  /// Creates a controller for the producer's browser `GPUDevice`.
  WebGpuTextureController({required JSObject device, this.premultipliedAlpha = false})
    : _device = _GpuDevice(device);

  final _GpuDevice _device;

  /// Whether the source texture contains premultiplied alpha for composition.
  /// When false, the browser presents the canvas as opaque.
  final bool premultipliedAlpha;

  web.HTMLCanvasElement? _canvas;
  _GpuCanvasContext? _context;
  String? _format;

  /// Whether a mounted view has acquired its WebGPU canvas context.
  bool get isAttached => _context != null;

  /// Enqueues a GPU copy of mip level zero to the attached canvas.
  ///
  /// [texture] must be a live single-layer, single-sample 2D `GPUTexture` in
  /// `rgba8unorm` or `bgra8unorm` format, with `COPY_SRC` usage, created on the
  /// device supplied to this controller. Submit the producer's writes before
  /// calling this method. Both submissions use the same queue, so no CPU wait
  /// is required. Later writes submitted on that queue are ordered after the
  /// copy. Multiple calls before a browser paint can display only the last copy.
  ///
  /// Returns false if no view is attached. A true return means the copy was
  /// submitted; WebGPU reports device mismatches and other GPU validation
  /// errors through error scopes or the device's uncaptured error event.
  bool present(JSObject texture) {
    final _GpuCanvasContext? context = _context;
    if (context == null) {
      return false;
    }
    final source = _GpuTexture(texture);
    final String format = source.format;
    if (format != 'rgba8unorm' && format != 'bgra8unorm') {
      throw ArgumentError('The texture format must be rgba8unorm or bgra8unorm.');
    }
    if (source.dimension != '2d' || source.depthOrArrayLayers != 1 || source.sampleCount != 1) {
      throw ArgumentError('The texture must be a single-layer, single-sample 2D texture.');
    }
    if ((source.usage & web.$GPUTextureUsage.COPY_SRC) == 0) {
      throw ArgumentError('The texture must have COPY_SRC usage.');
    }

    final int width = source.width;
    final int height = source.height;
    final web.HTMLCanvasElement canvas = _canvas!;
    if (canvas.width != width) {
      canvas.width = width;
    }
    if (canvas.height != height) {
      canvas.height = height;
    }
    if (_format != format) {
      context.configure(
        _CanvasConfiguration(
          device: _device,
          format: format,
          usage: web.$GPUTextureUsage.COPY_DST | web.$GPUTextureUsage.RENDER_ATTACHMENT,
          alphaMode: premultipliedAlpha ? 'premultiplied' : 'opaque',
        ),
      );
      _format = format;
    }

    final _GpuCommandEncoder encoder = _device.createCommandEncoder();
    encoder.copyTextureToTexture(
      _TextureCopy(texture: source),
      _TextureCopy(texture: context.getCurrentTexture()),
      _CopyExtent(width: width, height: height),
    );
    _device.queue.submit(<JSObject>[encoder.finish()].toJS);
    return true;
  }

  void _attach(web.HTMLCanvasElement canvas) {
    if (_context != null) {
      throw StateError('A WebGpuTextureController can be attached to only one view at a time.');
    }
    final JSObject? context = canvas.getContext('webgpu');
    if (context == null) {
      throw UnsupportedError('This browser does not provide a WebGPU canvas context.');
    }
    _canvas = canvas;
    _context = _GpuCanvasContext(context);
  }

  void _detach(web.HTMLCanvasElement canvas) {
    if (_canvas == canvas) {
      if (_format != null) {
        _context!.unconfigure();
      }
      _format = null;
      _context = null;
      _canvas = null;
    }
  }
}

/// A browser canvas that displays frames submitted to [controller].
///
/// Give this view bounded layout constraints. The canvas fits those bounds and
/// its backing size follows the source texture in physical pixels. Frames are
/// composed as an HTML platform view, with the usual platform-view limitations
/// (for example, scene image capture does not include its pixels).
class WebGpuTextureView extends StatefulWidget {
  /// Creates a view for frames submitted to [controller].
  const WebGpuTextureView({super.key, required this.controller, this.onReady});

  /// The controller that presents frames to this view.
  final WebGpuTextureController controller;

  /// Called after the Flutter frame in which the canvas is attached to
  /// [controller], including when the controller is replaced. The first frame
  /// can be submitted here.
  final VoidCallback? onReady;

  @override
  State<WebGpuTextureView> createState() => _WebGpuTextureViewState();
}

class _WebGpuTextureViewState extends State<WebGpuTextureView> {
  web.HTMLCanvasElement? _canvas;

  void _attach(web.HTMLCanvasElement canvas) {
    final WebGpuTextureController controller = widget.controller;
    controller._attach(canvas);
    if (widget.onReady == null) {
      return;
    }
    WidgetsBinding.instance.addPostFrameCallback((Duration _) {
      if (mounted && widget.controller == controller && identical(_canvas, canvas)) {
        widget.onReady?.call();
      }
    });
    WidgetsBinding.instance.ensureVisualUpdate();
  }

  @override
  void didUpdateWidget(WebGpuTextureView oldWidget) {
    super.didUpdateWidget(oldWidget);
    final web.HTMLCanvasElement? canvas = _canvas;
    if (oldWidget.controller != widget.controller && canvas != null) {
      oldWidget.controller._detach(canvas);
      _attach(canvas);
    }
  }

  @override
  void dispose() {
    final web.HTMLCanvasElement? canvas = _canvas;
    if (canvas != null) {
      widget.controller._detach(canvas);
    }
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => HtmlElementView.fromTagName(
    tagName: 'canvas',
    hitTestBehavior: PlatformViewHitTestBehavior.transparent,
    onElementCreated: (Object element) {
      if (!mounted) {
        return;
      }
      final canvas = element as web.HTMLCanvasElement;
      canvas.style.pointerEvents = 'none';
      _canvas = canvas;
      _attach(canvas);
    },
  );
}

// package:web currently exposes the usage flags but not the WebGPU interfaces.
extension type _GpuDevice(JSObject _) implements JSObject {
  external _GpuQueue get queue;
  external _GpuCommandEncoder createCommandEncoder();
}

extension type _GpuQueue(JSObject _) implements JSObject {
  external void submit(JSArray<JSObject> commandBuffers);
}

extension type _GpuCommandEncoder(JSObject _) implements JSObject {
  external void copyTextureToTexture(
    _TextureCopy source,
    _TextureCopy destination,
    _CopyExtent size,
  );
  external JSObject finish();
}

extension type _GpuTexture(JSObject _) implements JSObject {
  external String get format;
  external String get dimension;
  external int get depthOrArrayLayers;
  external int get sampleCount;
  external int get usage;
  external int get width;
  external int get height;
}

extension type _GpuCanvasContext(JSObject _) implements JSObject {
  external void configure(_CanvasConfiguration configuration);
  external _GpuTexture getCurrentTexture();
  external void unconfigure();
}

extension type _CanvasConfiguration._(JSObject _) implements JSObject {
  external factory _CanvasConfiguration({
    required _GpuDevice device,
    required String format,
    required int usage,
    required String alphaMode,
  });
}

extension type _TextureCopy._(JSObject _) implements JSObject {
  external factory _TextureCopy({required _GpuTexture texture});
}

extension type _CopyExtent._(JSObject _) implements JSObject {
  external factory _CopyExtent({required int width, required int height});
}
