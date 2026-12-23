// Copyright 2026 The Flutter Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Vulkan loader discovery and instance creation for MoltenVK on macOS.

use ash::{Entry, ext, khr, vk};
use std::{ffi::CStr, path::PathBuf};
use wgpu::hal::vulkan;

pub(super) fn create_instance(desc: &wgpu::InstanceDescriptor) -> Result<wgpu::Instance, String> {
    let entry = load_entry()?;
    let loader_version = unsafe { entry.try_enumerate_instance_version() }
        .map_err(|error| format!("Querying the Vulkan loader version failed: {error}"))?
        .unwrap_or(vk::API_VERSION_1_0);
    let version = loader_version.min(vk::API_VERSION_1_3);
    let mut extensions = vulkan::Instance::desired_extensions(&entry, version, desc.flags)
        .map_err(|error| format!("Querying Vulkan instance extensions failed: {error}"))?;
    let validation_layer = c"VK_LAYER_KHRONOS_validation";
    let mut layers = Vec::new();
    let mut validation_features = Vec::new();
    if desc.flags.intersects(
        wgpu::InstanceFlags::VALIDATION
            | wgpu::InstanceFlags::GPU_BASED_VALIDATION
            | wgpu::InstanceFlags::DEBUG_PRINTF,
    ) {
        let available = unsafe { entry.enumerate_instance_layer_properties() }
            .map_err(|error| format!("Querying Vulkan layers failed: {error}"))?;
        if available
            .iter()
            .any(|layer| layer.layer_name_as_c_str() == Ok(validation_layer))
        {
            layers.push(validation_layer.as_ptr());
            let layer_extensions =
                unsafe { entry.enumerate_instance_extension_properties(Some(validation_layer)) }
                    .map_err(|error| {
                        format!("Querying Vulkan validation layer extensions failed: {error}")
                    })?;
            if layer_extensions.iter().any(|extension| {
                extension.extension_name_as_c_str() == Ok(ext::validation_features::NAME)
            }) {
                extensions.push(ext::validation_features::NAME);
                use vk::ValidationFeatureEnableEXT as Feature;
                validation_features.push(Feature::SYNCHRONIZATION_VALIDATION);
                if desc
                    .flags
                    .contains(wgpu::InstanceFlags::GPU_BASED_VALIDATION)
                {
                    validation_features.extend([
                        Feature::GPU_ASSISTED,
                        Feature::GPU_ASSISTED_RESERVE_BINDING_SLOT,
                    ]);
                }
                if desc.flags.contains(wgpu::InstanceFlags::DEBUG_PRINTF) {
                    validation_features.push(Feature::DEBUG_PRINTF);
                }
            }
        } else {
            log::warn!(
                "Vulkan validation requested but VK_LAYER_KHRONOS_validation is unavailable"
            );
        }
    }
    let mut flags = vk::InstanceCreateFlags::empty();
    if extensions.contains(&khr::portability_enumeration::NAME) {
        flags |= vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR;
    }
    let extension_names: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
    let info = vk::ApplicationInfo::default()
        .application_name(c"Flutter Rust Shell")
        .api_version(version);
    let mut create_info = vk::InstanceCreateInfo::default()
        .flags(flags)
        .application_info(&info)
        .enabled_layer_names(&layers)
        .enabled_extension_names(&extension_names);
    let mut debug_info = vk::DebugUtilsMessengerCreateInfoEXT::default()
        .message_severity(
            vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
                | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING
                | vk::DebugUtilsMessageSeverityFlagsEXT::INFO,
        )
        .message_type(
            vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
                | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
                | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
        )
        .pfn_user_callback(Some(log_validation));
    let debug = extensions.contains(&ext::debug_utils::NAME);
    if debug {
        create_info = create_info.push_next(&mut debug_info);
    }
    let mut validation_info =
        vk::ValidationFeaturesEXT::default().enabled_validation_features(&validation_features);
    if !validation_features.is_empty() {
        create_info = create_info.push_next(&mut validation_info);
    }

    let raw = unsafe { entry.create_instance(&create_info, None) }
        .map_err(|error| format!("Creating the Vulkan instance failed: {error}"))?;
    let messenger = if debug {
        let utils = ext::debug_utils::Instance::new(&entry, &raw);
        match unsafe { utils.create_debug_utils_messenger(&debug_info, None) } {
            Ok(messenger) => Some((utils, messenger)),
            Err(error) => {
                log::warn!("Creating the Vulkan debug messenger failed: {error}");
                None
            }
        }
    } else {
        None
    };
    let owned_raw = raw.clone();
    let loader = entry.clone();
    let destroy: wgpu::hal::DropCallback = Box::new(move || unsafe {
        if let Some((utils, messenger)) = messenger {
            utils.destroy_debug_utils_messenger(messenger, None);
        }
        owned_raw.destroy_instance(None);
        drop(loader);
    });
    // The instance was created with this entry, API version and all of the
    // extensions requested by wgpu. The callback owns its destruction.
    let instance = unsafe {
        vulkan::Instance::from_raw(
            entry,
            raw,
            version,
            0,
            None,
            extensions,
            desc.flags,
            desc.memory_budget_thresholds,
            false,
            wgpu::VulkanSwapchainKind::Native,
            None,
            Some(destroy),
        )
    }
    .map_err(|error| format!("Importing the Vulkan instance into wgpu failed: {error}"))?;
    Ok(unsafe { wgpu::Instance::from_hal::<vulkan::Api>(instance) })
}

unsafe extern "system" fn log_validation(
    severity: vk::DebugUtilsMessageSeverityFlagsEXT,
    _: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _: *mut std::ffi::c_void,
) -> vk::Bool32 {
    // Vulkan keeps the callback data and the message live for this call.
    let Some(data) = (unsafe { data.as_ref() }).filter(|data| !data.p_message.is_null()) else {
        return vk::FALSE;
    };
    // A user-supplied logger must not unwind through the Vulkan loader.
    let _ = std::panic::catch_unwind(|| {
        let message = unsafe { CStr::from_ptr(data.p_message) }.to_string_lossy();
        match severity {
            vk::DebugUtilsMessageSeverityFlagsEXT::ERROR => log::error!("{message}"),
            vk::DebugUtilsMessageSeverityFlagsEXT::WARNING => log::warn!("{message}"),
            _ => log::info!("{message}"),
        }
    });
    vk::FALSE
}

fn load_entry() -> Result<Entry, String> {
    if let Some(path) = std::env::var_os("FLUTTER_RUST_VULKAN_LIBRARY") {
        let path = PathBuf::from(path);
        match unsafe { Entry::load_from(&path) } {
            Ok(entry) => {
                log::info!("Loaded the Vulkan loader from {}", path.display());
                return Ok(entry);
            }
            Err(error) => log::warn!(
                "FLUTTER_RUST_VULKAN_LIBRARY={} failed to load ({error}); searching default locations",
                path.display()
            ),
        }
    }
    let default_error = match unsafe { Entry::load() } {
        Ok(entry) => return Ok(entry),
        Err(error) => error,
    };

    // dyld cannot always find bundled or Homebrew libraries by leaf name.
    const NAMES: [&str; 2] = ["libvulkan.1.dylib", "libvulkan.dylib"];
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(directory) = exe.parent()
    {
        for name in NAMES {
            candidates.push(directory.join(name));
            candidates.push(directory.join("../Frameworks").join(name));
        }
    }
    for prefix in ["/opt/homebrew/lib", "/usr/local/lib"] {
        for name in NAMES {
            candidates.push(PathBuf::from(prefix).join(name));
        }
    }
    for candidate in candidates.iter().filter(|path| path.is_file()) {
        match unsafe { Entry::load_from(candidate) } {
            Ok(entry) => {
                log::info!("Loaded the Vulkan loader from {}", candidate.display());
                return Ok(entry);
            }
            Err(error) => log::warn!(
                "Vulkan loader {} failed to load: {error}",
                candidate.display()
            ),
        }
    }
    Err(format!(
        "No Vulkan loader could be loaded ({default_error}); searched {candidates:?}"
    ))
}
