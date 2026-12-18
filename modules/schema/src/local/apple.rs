//! Project only the app approvals used by a selected Apple provider.
use super::*;

#[derive(Default, serde::Serialize)]
pub struct AppleAccess {
    pub names: Vec<String>,
    pub purposes: BTreeMap<String, String>,
    pub schemes: BTreeSet<String>,
}

pub fn apple_access(
    app: &Path,
    id: &str,
    target: Target,
    required: &[GrantSpec],
) -> Result<AppleAccess, String> {
    let mut result = AppleAccess::default();
    if required.is_empty() {
        return Ok(result);
    }
    let bytes = fs::read(child(app, "app.json")?).map_err(|e| e.to_string())?;
    let manifest: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    for grant in required {
        let name = approved_capability(&manifest, id, grant)?;
        result.names.push(name.clone());
        let key = match name.as_str() {
            "auth.redirect" => {
                let settings = &manifest["host"][target.as_str()];
                let field = format!("host.{}.urlSchemes", target.as_str());
                if target == Target::Macos && settings.get("urlSchemes").is_none() {
                    // Older Mac apps register callback schemes as protocol handlers.
                    result.schemes.extend(protocol_routes(app)?.into_keys());
                } else if let Some(items) = settings["urlSchemes"].as_array() {
                    for value in items {
                        let scheme = value.as_str().unwrap_or_default().to_ascii_lowercase();
                        if !valid_scheme(&scheme) || matches!(scheme.as_str(), "http" | "https") {
                            return Err(format!("{id} needs a custom callback scheme in app.json {field} for {name}"));
                        }
                        result.schemes.insert(scheme);
                    }
                }
                if result.schemes.is_empty() {
                    return Err(format!(
                        "{id} needs an app callback scheme in app.json {field} for {name}"
                    ));
                }
                continue;
            }
            "media.camera" => "NSCameraUsageDescription",
            "photos.library" => "NSPhotoLibraryUsageDescription",
            "media.microphone" => "NSMicrophoneUsageDescription",
            // iOS ends an app whose code touches CoreBluetooth without this key.
            "device.bluetooth" => "NSBluetoothAlwaysUsageDescription",
            _ => continue,
        };
        let purpose = manifest["apple"]["permissions"][key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("{id} requires a purpose for {name} in app.json apple.permissions.{key}")
            })?;
        result.purposes.insert(key.into(), purpose.into());
    }
    Ok(result)
}
