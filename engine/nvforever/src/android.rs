//! Android platform boundary. See docs/design/android.md; game files stay read-only.
use jni::{objects::JObject, JavaVM};

/// Read the installed Vulkan driver's published identity without changing device settings.
pub fn vulkan_driver_info() -> Result<String, String> {
    use ash::vk;

    // SAFETY: this only loads Android's system Vulkan loader and queries its public interface.
    let entry = unsafe { ash::Entry::load() }.map_err(|error| error.to_string())?;
    // SAFETY: a global query through the loaded Vulkan entry.
    let loader_version = unsafe { entry.try_enumerate_instance_version() }
        .map_err(|error| format!("vkEnumerateInstanceVersion: {error}"))?
        .unwrap_or(vk::API_VERSION_1_0)
        .min(vk::API_VERSION_1_1);
    // SAFETY: a global query through the loaded Vulkan entry.
    let instance_extensions = unsafe { entry.enumerate_instance_extension_properties(None) }
        .map_err(|error| format!("vkEnumerateInstanceExtensionProperties: {error}"))?;
    let properties2_extension = ash::khr::get_physical_device_properties2::NAME;
    let properties2_available = loader_version >= vk::API_VERSION_1_1
        || instance_extensions
            .iter()
            .any(|extension| extension.extension_name_as_c_str() == Ok(properties2_extension));
    let enabled_extensions = if loader_version < vk::API_VERSION_1_1 && properties2_available {
        vec![properties2_extension.as_ptr()]
    } else {
        Vec::new()
    };
    let app = vk::ApplicationInfo::default()
        .application_name(c"NVForever Launcher")
        .engine_name(c"NVForever")
        .api_version(loader_version);
    let create = vk::InstanceCreateInfo::default()
        .application_info(&app)
        .enabled_extension_names(&enabled_extensions);
    // SAFETY: a temporary instance with only the properties extension when required.
    let instance = unsafe { entry.create_instance(&create, None) }
        .map_err(|error| format!("vkCreateInstance: {error}"))?;
    let result = (|| {
        // SAFETY: query only the physical devices owned by this temporary instance.
        let devices = unsafe { instance.enumerate_physical_devices() }
            .map_err(|error| format!("vkEnumeratePhysicalDevices: {error}"))?;
        if devices.is_empty() {
            return Err("The Vulkan loader found no physical devices.".to_string());
        }
        let properties2 = properties2_available
            .then(|| ash::khr::get_physical_device_properties2::Instance::new(&entry, &instance));
        let mut descriptions = Vec::with_capacity(devices.len());
        for device in devices {
            // SAFETY: device belongs to the live temporary instance.
            let properties = unsafe { instance.get_physical_device_properties(device) };
            let gpu = properties
                .device_name_as_c_str()
                .map_or_else(|_| "Unnamed GPU".to_string(), |name| name.to_string_lossy().into_owned());
            let version = format!(
                "Vulkan {}.{}",
                vk::api_version_major(properties.api_version),
                vk::api_version_minor(properties.api_version)
            );
            let mut description = format!("{gpu} · {version}");
            let device_extensions = if properties2_available {
                // SAFETY: query extensions for this physical device from the same instance.
                unsafe { instance.enumerate_device_extension_properties(device) }
                    .map_err(|error| format!("vkEnumerateDeviceExtensionProperties: {error}"))?
            } else {
                Vec::new()
            };
            let has_driver_properties = properties.api_version >= vk::API_VERSION_1_2
                || device_extensions.iter().any(|extension| {
                    extension.extension_name_as_c_str()
                        == Ok(ash::khr::driver_properties::NAME)
                });
            if has_driver_properties {
                if let Some(loader) = &properties2 {
                    let mut driver = vk::PhysicalDeviceDriverPropertiesKHR::default();
                    let mut queried = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
                    // SAFETY: the extension or Vulkan core version above provides this query.
                    unsafe { loader.get_physical_device_properties2(device, &mut queried) };
                    let name = driver.driver_name_as_c_str()
                        .map_or_else(|_| "Unknown driver".to_string(), |name| name.to_string_lossy().into_owned());
                    let label = if driver.driver_id == vk::DriverId::MESA_TURNIP {
                        "Turnip"
                    } else {
                        name.as_str()
                    };
                    let detail = driver.driver_info_as_c_str()
                        .map_or_else(|_| String::new(), |info| info.to_string_lossy().into_owned());
                    description.push_str(&format!(" · {label}"));
                    if !detail.is_empty() && detail != name {
                        description.push_str(&format!(" · {detail}"));
                    }
                }
            } else {
                description.push_str(" · Driver identity is not exposed by this device");
            }
            descriptions.push(description);
        }
        Ok(descriptions.join("\n"))
    })();
    // SAFETY: no Vulkan resources created from the instance escape the queries above.
    unsafe { instance.destroy_instance(None) };
    result
}

pub(crate) fn activity_string(method: &str, argument: Option<&str>) -> Result<String, String> {
    let app = bevy::android::ANDROID_APP
        .get()
        .ok_or("Android activity is not ready")?;
    // SAFETY: AndroidApp owns the VM and activity global reference for this call.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.map_err(|e| e.to_string())?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    // Polling controller metadata runs repeatedly on a possibly already-attached
    // thread. Bound every call's local JNI references, including the returned String.
    let result = env.with_local_frame(16, |env| -> Result<String, jni::errors::Error> {
        let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
        let value = match argument {
            Some(text) => {
                let text = env.new_string(text)?;
                env.call_method(
                    &activity,
                    method,
                    "(Ljava/lang/String;)Ljava/lang/String;",
                    &[(&text).into()],
                )
            }
            None => env.call_method(&activity, method, "()Ljava/lang/String;", &[]),
        }?
        .l()?;
        let value = value.into();
        let text: String = env.get_string(&value)?.into();
        Ok(text)
    });
    if result.is_err() && env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    result.map_err(|error| error.to_string())
}

/// The Java launcher has extracted this APK's schemas and imported the user's game.
pub fn prepare() -> Result<Vec<String>, String> {
    let app = bevy::android::ANDROID_APP
        .get()
        .ok_or("Android activity is not ready")?;
    let files = app
        .internal_data_path()
        .ok_or("Android internal files directory is unavailable")?;
    // Before the engine starts any threads. Saves/logs and the imported game are separate.
    std::env::set_var("NVFOREVER_HOME", files.join("home"));
    std::env::set_var("NVF_REPORTS", "0");
    std::env::set_var("WGPU_BACKEND", "vulkan");
    // The function catalogue is built into the program (#7897): no file to name.
    crate::android_controller::install();
    let extra: Vec<String> =
        serde_json::from_str(&activity_string("startupArgs", None)?).map_err(|e| e.to_string())?;
    let mut args = crate::android_startup_line(extra);
    for (flag, path) in [
        ("--esm-schema", "runtime/schemas/fnv"),
        ("--nif-schema", "runtime/schemas/nif"),
    ] {
        if !args.iter().any(|s| s.split('=').next() == Some(flag)) {
            args.extend([flag.to_string(), files.join(path).display().to_string()]);
        }
    }
    Ok(args)
}

/// Restart the separate game process through the Android launcher, never an executable.
pub fn restart(args: &[String]) -> Result<(), String> {
    let json = serde_json::to_string(args).map_err(|e| e.to_string())?;
    let result = activity_string("restartEngine", Some(&json))?;
    if result.is_empty() {
        Ok(())
    } else {
        Err(result)
    }
}

/// Return to the launcher and release the game process after the engine exits.
pub fn stopped(reason: &str) {
    if let Err(error) = activity_string("engineStopped", Some(reason)) {
        eprintln!("Android activity exit failed: {error}");
    }
}
