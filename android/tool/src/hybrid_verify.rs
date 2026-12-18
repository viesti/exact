//! Two-stage, race-free, non-circular verification for Android hybrid and embedded-world APKs
//! (`LLP 1224.000` D3).
//!
//! Stage 1 audits private unstripped `.so` copies via demangled `llvm-nm` (`no_driver` plus zero
//! `naga::`/`4naga`/`libnaga` symbols on embedded world libraries). Stage 2 validates the staged
//! signed APK before atomic publication: ZIP32 layout (at most 16 core entries plus verified
//! SDK resources and allowlisted app assets, `4..=512` total), stored uncompressed
//! 16 KiB `PT_LOAD`-aligned ELF64 AArch64 libraries, platform-only `NEEDED` libs, zero WGSL payload
//! `extractNativeLibs=false`, release-not-debuggable, no default cleartext traffic, cryptographic
//! `apksigner verify`, and `ExactWorldSurface` DEX P9 zero-world isolation.

mod jni;
use crate::build::linked_symbols;
use crate::game::{self, PLATFORM};
use crate::sdk::{run, Sdk};
use crate::verify::{
    self, directory_in_range, elf, entry, half, launchable, native_extraction, signature,
};
use crate::world_table::{
    parse_worlds_value, resolve_world, world_stem, Baker, WorldPackage, WorldSpec,
};
use crate::{Result, TARGET_SDK};
use sha2::Digest;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const HYBRID_LIB: &str = "lib/arm64-v8a/libexact_android.so";
const SURFACE_LIB: &str = "lib/arm64-v8a/libexact_surface.so";
const HYBRID_PLAN: &str = "assets/app.plan";
const MODULES: &str = "assets/ExactModules.json";
const HYBRID_ADMISSION: &str = "assets/app.plan.admission.json";
const HYBRID_VECTORS: &str = "assets/vectors.bin";
const HYBRID_IBC: &str = "assets/app.ibc";
const HYBRID_LAUNCH_EXLS: &str = "assets/launch.exls";
const HYBRID_FONT_STACKS: &str = "assets/font-stacks.json";
const WORLD_NAME_ASSET: &str = "assets/world.name";
const BUNDLED_ASSET_PREFIX: &str = "assets/app_assets/";
/// Core entries include the inventory for SDK resources, which are checked individually.
const HYBRID_MAX_CORE_ENTRIES: usize = 16;
/// Maximum total ZIP entries in a hybrid APK, including resources and assets.
const HYBRID_MAX_ENTRIES: usize = 512;
const BUNDLED_IMAGE_EXTS: [&str; 8] = [
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".heic", ".heif",
];
const BUNDLED_VIDEO_EXTS: [&str; 2] = [".mp4", ".m4v"];
const BUNDLED_FONT_EXTS: [&str; 2] = [".ttf", ".otf"];
/// Maximum size of one bundled video clip (10 MiB) and total bundled video payload (32 MiB).
const BUNDLED_VIDEO_MAX_CLIP_BYTES: u64 = 10 * 1024 * 1024;
const BUNDLED_VIDEO_MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum size of one bundled font face (8 MiB) and total bundled font payload (24 MiB).
const BUNDLED_FONT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const BUNDLED_FONT_MAX_TOTAL_BYTES: u64 = 24 * 1024 * 1024;
/// A local-dev origin rewrite (`build.sh --origin`), admitted only with `--allow-cleartext`.
const ORIGIN_ASSET: &str = "assets/exact-origin.txt";
const WORLD_SURFACE_CLASS: &str = "dev.exact.shell.ExactWorldSurface";
const WORLD_GLYPHS_CLASS: &str = "dev.exact.shell.ExactWorldGlyphs";
const IBEX_NATIVE_CLASS: &str = "exact.android.IbexNative";
const IBEX_NATIVE_EXPORT_PREFIX: &str = "Java_exact_android_IbexNative_";
const IBEX_NATIVE_STANDALONE_EXPORT: &str = "Java_exact_android_IbexNative_createWithKeptAndIbc";
const IBEX_NATIVE_IN_APP_EXPORT: &str = "Java_exact_android_IbexNative_createInAppWithIbc";
const NATIVE_IN_APP_EXPORT: &str = "Java_exact_android_Native_createInApp";
const DYNAMIC_PALETTE_NATIVE_CLASS: &str = "exact.android.DynamicPaletteNative";
const DYNAMIC_PALETTE_HELPER_CLASS: &str = "exact.android.ExactDynamicPalette";
const DYNAMIC_PALETTE_SYMBOL: &str = "Java_exact_android_DynamicPaletteNative_setDynamicPalette";
const NATIVE_VIEW_HOST_CLASS: &str = "exact.android.ExactNativeViewHost";
const NATIVE_VIEW_MODULE_CLASS: &str = "exact.android.ExactModule";
const NATIVE_VIEW_INSTANCE_CLASS: &str = "exact.android.ExactNativeInstance";
const NATIVE_VIEW_EVENTS_CLASS: &str = "exact.android.ExactNativeEvents";
const NATIVE_VIEW_CONTAINER_CLASS: &str = "exact.android.ExactNativeContainer";
const NATIVE_VIEW_ENTRY_CLASS: &str = "exact.android.app.GeneratedExactModuleEntry";
const NATIVE_VIEW_CAPABILITY_SYMBOL: &str =
    "Java_exact_android_ExactNativeViewHost_nativeCapability";
const HYBRID_ACTIVITY: &str = "exact.android.ExactActivity";
const HYBRID_MIN_SDK: u32 = 29;
const WORLD_MIN_SDK: u32 = 33;

// In-tree worlds whose symbols reveal a second world in the surface library.
const BUILT_IN_WORLDS: [&str; 5] = [
    "exact-game-plant-life",
    "exact-game-vector-swarm",
    "chronobounce",
    "exact-game-drift",
    "exact-game-greybox",
];

/// Options for [`verify_hybrid_apk`].
#[derive(Clone, Debug, Default)]
pub struct HybridVerifyOptions {
    pub apk: PathBuf,
    pub app_dir: Option<PathBuf>,
    pub package_override: Option<String>,
    pub world_override: Option<Option<String>>,
    pub unstripped_android: Option<PathBuf>,
    pub unstripped_surface: Option<PathBuf>,
    pub allow_cleartext: bool,
    pub expect_dynamic_colours: bool,
    pub expect_native_views: Option<bool>,
}

/// Verified byte breakdown of a signed hybrid or embedded-world APK.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HybridSizes {
    pub apk: u64,
    pub android_library: u64,
    pub surface_library: u64,
    pub dex: u64,
    pub resources: u64,
    pub plan: u64,
    pub shaders: u64,
    pub signature: u64,
    pub zip_overhead: u64,
}

/// Resolved package and world expectations derived independently from `app.json` and overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HybridExpectation {
    pub package: String,
    pub world: Option<WorldPackage>,
    pub min_sdk: u32,
    pub allow_cleartext: bool,
}

/// External tool interface for Stage 1 & Stage 2 verification (mocked in hostless W1 tests).
pub(crate) trait HybridTools {
    fn inspect(&self) -> Result<(String, String)>;
    fn needed(&self, entry_name: &str, library: &[u8]) -> Result<String>;
    fn exported(&self, entry_name: &str, library: &[u8]) -> Result<String>;
    fn dynamic_symbols(&self, entry_name: &str, library: &[u8]) -> Result<String>;
    fn unstripped_symbols(&self, label: &str, path: &Path) -> Result<String>;
    fn verify_shader_bundle(
        &self,
        world: &WorldPackage,
        entry_name: &str,
        bytes: &[u8],
        assets: Option<(&str, &[u8])>,
    ) -> Result<()>;
}

struct LiveTools<'a> {
    sdk: &'a Sdk,
    workspace: Option<&'a Path>,
    apk: &'a Path,
    scratch: &'a Path,
}

impl LiveTools<'_> {
    fn extract(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let flat = name.rsplit('/').next().unwrap_or(name);
        let path = self.scratch.join(flat);
        fs::write(&path, bytes).map_err(|e| format!("extract hybrid APK entry {name}: {e}"))?;
        Ok(path)
    }
}

impl HybridTools for LiveTools<'_> {
    fn inspect(&self) -> Result<(String, String)> {
        verify::inspect(self.sdk, self.apk)
    }

    fn needed(&self, entry_name: &str, library: &[u8]) -> Result<String> {
        let path = self.extract(entry_name, library)?;
        run(
            self.sdk
                .command(&self.sdk.nm.with_file_name("llvm-readelf"))
                .arg("--dynamic")
                .arg(&path),
            &format!("read {entry_name} dynamic section"),
        )
    }

    fn exported(&self, entry_name: &str, library: &[u8]) -> Result<String> {
        let path = self.extract(entry_name, library)?;
        run(
            self.sdk
                .command(&self.sdk.nm)
                .args(["--dynamic", "--defined-only", "--format=posix"])
                .arg(&path),
            &format!("read {entry_name} dynamic exports"),
        )
    }
    fn dynamic_symbols(&self, entry_name: &str, library: &[u8]) -> Result<String> {
        let path = self.extract(entry_name, library)?;
        run(
            self.sdk
                .command(&self.sdk.nm)
                .args(["--dynamic", "--defined-only"])
                .arg(&path),
            &format!("read {entry_name} dynamic symbols"),
        )
    }

    fn unstripped_symbols(&self, _label: &str, path: &Path) -> Result<String> {
        linked_symbols(self.sdk, path)
    }

    fn verify_shader_bundle(
        &self,
        world: &WorldPackage,
        entry_name: &str,
        bytes: &[u8],
        assets: Option<(&str, &[u8])>,
    ) -> Result<()> {
        let workspace = self
            .workspace
            .ok_or("world verification needs a source checkout")?;
        let path = self.extract(entry_name, bytes)?;
        if world.baker == Baker::Standalone {
            return game::verify_bundles_with(workspace, self.sdk, &[path]);
        }
        let assets = assets
            .map(|(name, bytes)| self.extract(name, bytes))
            .transpose()?;
        let mut cmd = crate::build::cargo(workspace, self.sdk);
        world.verify_command(&mut cmd, &path, assets.as_deref());
        run(&mut cmd, "verify Vulkan shader bundle and SPIR-V modules").map(drop)
    }
}

/// Normalize a Contract `app.id` into an Android package name (matching `android/hybrid/build.sh`).
pub(crate) fn normalize_package(raw: &str) -> Result<String> {
    let folded = raw.trim().replace('-', "_");
    if folded.is_empty()
        || !folded.contains('.')
        || !folded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
    {
        return Err(format!("invalid Android package identifier {raw:?}"));
    }
    Ok(folded)
}

/// Derive expected package ID and expected world non-circularly from `<app-dir>/app.json`,
/// applying explicit `--package` override to package only without altering world detection.
/// Uses the canonical fail-closed single-`"world"` parser (`LLP 1225.001` D2).
pub(crate) fn resolve_expectations(options: &HybridVerifyOptions) -> Result<HybridExpectation> {
    let mut app_pkg: Option<String> = None;
    let mut app_world = None;
    if let Some(app_dir) = &options.app_dir {
        if !app_dir.is_dir() {
            return Err(format!(
                "--app-dir {} does not exist or is not a directory",
                app_dir.display()
            ));
        }
        let app_json = app_dir.join("app.json");
        if !matches!(app_json.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            if !app_json.is_file() {
                return Err(format!(
                    "read {}: expected a regular file",
                    app_json.display()
                ));
            }
            let text = fs::read_to_string(&app_json)
                .map_err(|e| format!("read {}: {e}", app_json.display()))?;
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("parse {}: {e}", app_json.display()))?;
            let id = value
                .get("app")
                .and_then(|a| a.get("id"))
                .and_then(|v| v.as_str())
                .or_else(|| value.get("id").and_then(|v| v.as_str()));
            if let Some(id) = id {
                app_pkg = Some(normalize_package(id)?);
            }
            app_world = parse_worlds_value(&value)?;
        }
    }
    let package = match &options.package_override {
        Some(raw) => normalize_package(raw)?,
        None => app_pkg.unwrap_or_else(|| "org.exact.app".into()),
    };
    let world = match &options.world_override {
        Some(None) => None,
        Some(Some(stem)) if app_world.as_ref().map(|w| &w.stem) != Some(stem) => {
            let package = BUILT_IN_WORLDS
                .into_iter()
                .find(|name| world_stem(name).is_ok_and(|s| s == *stem))
                .ok_or_else(|| format!("declare world {stem:?} in app.json and pass --app-dir"))?;
            Some(WorldSpec {
                package: package.to_owned(),
                stem: stem.clone(),
            })
        }
        _ => app_world,
    }
    .map(|spec| resolve_world(&crate::workspace()?, options.app_dir.as_deref(), spec))
    .transpose()?;
    let min_sdk = if world.is_some() {
        WORLD_MIN_SDK
    } else {
        HYBRID_MIN_SDK
    };
    Ok(HybridExpectation {
        package,
        world,
        min_sdk,
        allow_cleartext: options.allow_cleartext,
    })
}

/// Delivery-mode refusal guards in `exact_game_core::development` (LLP 1183.012 V12) that
/// intentionally ship in release game surfaces to reject `exact.dev/` commands.
const SURFACE_DEV_GUARDS: [&str; 5] = [
    "exact_game_core::development::topic_reserved",
    "exact_game_core::development::reserved",
    "exact_game_core::development::capsule_input",
    "exact_game_core::development::delivery",
    "exact_game_core::development::recording",
];

/// Verify that an app-specific `libexact_surface.so` does not leak unrelated in-tree
/// worlds or `exact_apple_world` (LLP 1225.001 D1/D2).
pub(crate) fn check_surface_world_isolation(
    package: &str,
    dependencies: &[String],
    symbols: &str,
) -> Result<()> {
    if symbols.contains("exact_apple_world::") {
        return Err(
            "libexact_surface.so leaked exact_apple_world symbols into an Android build (LLP 1225.001 D1)"
                .into(),
        );
    }
    // A wrapper can re-export one directly linked world's hosted_world.
    let mut can_wrap = !BUILT_IN_WORLDS.contains(&package);
    for name in BUILT_IN_WORLDS {
        let prefix = format!("{}::", name.replace('-', "_"));
        if name != package && symbols.contains(&prefix) {
            if can_wrap && dependencies.iter().any(|dep| dep == name) {
                can_wrap = false;
                continue;
            }
            return Err(format!(
                "libexact_surface.so for {package} leaked unrelated world symbol prefix {prefix} (LLP 1225.001 D2)"
            ));
        }
    }
    Ok(())
}

fn parse_nm_symbol_line(line: &str) -> Option<(char, &str)> {
    let mut parts = line.split_whitespace();
    let (addr, ty, name, extra) = (parts.next()?, parts.next()?, parts.next()?, parts.next());
    if extra.is_some() || !addr.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [ch] = ty.as_bytes() else {
        return None;
    };
    (ch.is_ascii_alphabetic() && !matches!(ch, b'U' | b'u')).then_some((*ch as char, name))
}

fn check_dynamic_colour_symbols(expect_dynamic_colours: bool, symbols: &str) -> Result<()> {
    let mut parsed_count = 0usize;
    let mut exported = false;
    let mut any_palette = false;
    for line in symbols.lines() {
        let Some((ty, name)) = parse_nm_symbol_line(line) else {
            continue;
        };
        parsed_count += 1;
        if name == DYNAMIC_PALETTE_SYMBOL
            || name.starts_with("Java_exact_android_DynamicPaletteNative_")
        {
            any_palette = true;
            if name == DYNAMIC_PALETTE_SYMBOL && matches!(ty, 'T' | 'W') {
                exported = true;
            }
        }
    }
    if parsed_count == 0 {
        return Err(format!(
            "{HYBRID_LIB} dynamic symbol table contains zero parseable symbols; verify packaged JNI exports"
        ));
    }
    if expect_dynamic_colours && !exported {
        return Err(format!(
            "{HYBRID_LIB} is missing exported {DYNAMIC_PALETTE_SYMBOL}; build with --cfg exact_dynamic_colours and JNI version script"
        ));
    }
    if !expect_dynamic_colours && any_palette {
        return Err(format!(
            "{HYBRID_LIB} leaked {DYNAMIC_PALETTE_SYMBOL} into a non-dynamic-colour build (violates P9)"
        ));
    }
    Ok(())
}

fn no_surface_driver_symbols(symbols: &str) -> Result<()> {
    if symbols.trim().is_empty() {
        return Err(
            "surface symbol table is empty; build libexact_surface.so with strip=false before stripping".into(),
        );
    }
    let filtered: String = symbols
        .lines()
        .filter(|line| {
            !line
                .split_whitespace()
                .last()
                .is_some_and(|sym| SURFACE_DEV_GUARDS.contains(&sym))
        })
        .collect::<Vec<_>>()
        .join("\n");
    if filtered.trim().is_empty() {
        return Ok(());
    }
    verify::no_driver(&filtered)
}

/// Refuse any `naga` translator symbol in demangled or mangled `llvm-nm` output (`LLP 1224.000` D3).
pub(crate) fn no_naga_symbols(symbols: &str) -> Result<()> {
    if symbols.trim().is_empty() {
        return Err(
            "surface symbol table is empty; build libexact_surface.so with strip=false before stripping".into(),
        );
    }
    for line in symbols.lines() {
        let lower = line.to_ascii_lowercase();
        if ["naga::", "4naga", "libnaga"]
            .iter()
            .any(|needle| lower.contains(needle))
        {
            return Err(format!(
                "surface library linked forbidden shader translator symbol {line}; build with --cfg exact_baked_shaders"
            ));
        }
    }
    Ok(())
}

/// Refuse raw WGSL shader fragments in the stripped `libexact_surface.so` bytes.
pub(crate) fn no_wgsl_payload(bytes: &[u8]) -> Result<()> {
    for needle in [
        b"@vertex" as &[u8],
        b"@fragment",
        b"@compute",
        b"@workgroup_size",
        b"fn vs_main",
        b"fn fs_main",
        b"@group(",
        b"@binding(",
        b"var<uniform>",
        b"var<storage",
        b"fn exact_cloud_transmittance",
        b"fn fx_translucency",
        b"fn exact_road_elevation",
        b"fn particle_picture",
        b"fn sdf_box",
        b"lit_payloads[",
    ] {
        if bytes.windows(needle.len()).any(|w| w == needle) {
            let text = String::from_utf8_lossy(needle);
            return Err(format!(
                "{SURFACE_LIB} contains raw WGSL marker `{text}`; build with --cfg exact_baked_shaders"
            ));
        }
    }
    Ok(())
}

/// Refuse any shared library in `llvm-readelf --dynamic` not provided by the Android platform.
pub(crate) fn check_platform_needed(entry_name: &str, dynamic: &str) -> Result<()> {
    let needed: Vec<_> = dynamic
        .lines()
        .filter(|line| line.contains("(NEEDED)"))
        .filter_map(|line| line.split_once("Shared library: [")?.1.strip_suffix(']'))
        .collect();
    if needed.is_empty() {
        return Err(format!("{entry_name} names no needed platform library"));
    }
    if let Some(bad) = needed.iter().find(|name| !PLATFORM.contains(name)) {
        return Err(format!(
            "{entry_name} needs {bad}, which Android does not provide; link it statically"
        ));
    }
    Ok(())
}

/// Refuse any non-allowlisted `android:usesCleartextTraffic` value on `<application>` unless
/// explicitly opted in. Uses `verify::attribute` so duplicate `<application>` elements, resource
/// references (`@bool/...`), and raw `aapt2` boolean encodings (`(type 0x12)0xffffffff`) all fail
/// closed (`P13`).
pub(crate) fn check_cleartext(tree: &str, allow_cleartext: bool) -> Result<()> {
    let values = verify::attribute(
        tree,
        "      E: application ",
        "usesCleartextTraffic(0x010104ec)",
    )
    .ok_or("AndroidManifest.xml must declare exactly one <application>; rebuild the manifest")?;
    if !allow_cleartext && !matches!(values.as_slice(), [] | ["false"]) {
        return Err(format!(
            "release hybrid APK declares non-false android:usesCleartextTraffic ({values:?}); omit cleartext traffic or pass --allow-cleartext for local dev"
        ));
    }
    Ok(())
}

fn dex_entry_index(name: &str) -> Option<usize> {
    if name == "classes.dex" {
        return Some(1);
    }
    let digits = name.strip_prefix("classes")?.strip_suffix(".dex")?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let idx = digits.parse::<usize>().ok()?;
    (idx >= 2).then_some(idx)
}

/// Parse `exact-android-tool verify-hybrid` CLI arguments, rejecting conflicting flags.
pub fn parse_verify_hybrid_args(
    rest: &[std::ffi::OsString],
    usage: &str,
) -> Result<HybridVerifyOptions> {
    let Some(apk) = rest.first() else {
        return Err(format!("missing APK path for verify-hybrid; {usage}"));
    };
    let mut opts = HybridVerifyOptions {
        apk: PathBuf::from(apk),
        ..Default::default()
    };
    let mut i = 1;
    while i < rest.len() {
        let flag = rest[i].to_str().unwrap_or("");
        match flag {
            "--app-dir" => {
                i += 1;
                opts.app_dir = Some(PathBuf::from(
                    rest.get(i).ok_or("missing path after --app-dir")?,
                ));
            }
            "--package" => {
                i += 1;
                opts.package_override = Some(
                    rest.get(i)
                        .and_then(|s| s.to_str())
                        .ok_or("missing package after --package")?
                        .to_owned(),
                );
            }
            "--expect-world" => {
                i += 1;
                let name = rest
                    .get(i)
                    .and_then(|s| s.to_str())
                    .ok_or("missing world name after --expect-world")?
                    .to_owned();
                opts.world_override = Some(Some(name));
            }
            "--no-world" => {
                opts.world_override = Some(None);
            }
            "--expect-native-views" => {
                if opts.expect_native_views == Some(false) {
                    return Err(
                        "conflicting verify-hybrid flags: --expect-native-views and --no-native-views"
                            .into(),
                    );
                }
                opts.expect_native_views = Some(true);
            }
            "--no-native-views" => {
                if opts.expect_native_views == Some(true) {
                    return Err(
                        "conflicting verify-hybrid flags: --expect-native-views and --no-native-views"
                            .into(),
                    );
                }
                opts.expect_native_views = Some(false);
            }
            "--unstripped-android" => {
                i += 1;
                opts.unstripped_android = Some(PathBuf::from(
                    rest.get(i)
                        .ok_or("missing path after --unstripped-android")?,
                ));
            }
            "--unstripped-surface" => {
                i += 1;
                opts.unstripped_surface = Some(PathBuf::from(
                    rest.get(i)
                        .ok_or("missing path after --unstripped-surface")?,
                ));
            }
            "--allow-cleartext" => {
                opts.allow_cleartext = true;
            }
            "--expect-dynamic-colours" => {
                opts.expect_dynamic_colours = true;
            }
            other => return Err(format!("unknown verify-hybrid flag {other:?}; {usage}")),
        }
        i += 1;
    }
    Ok(opts)
}

fn valid_bundled_asset_rel(name: &str) -> Option<&str> {
    let rel = name.strip_prefix(BUNDLED_ASSET_PREFIX)?;
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.'))
    {
        return None;
    }
    Some(rel)
}

fn is_bundled_image_asset(name: &str) -> bool {
    let Some(rel) = valid_bundled_asset_rel(name) else {
        return false;
    };
    let lower = rel.to_ascii_lowercase();
    BUNDLED_IMAGE_EXTS.iter().any(|ext| lower.ends_with(ext))
}

fn is_bundled_video_asset(name: &str) -> bool {
    let Some(rel) = valid_bundled_asset_rel(name) else {
        return false;
    };
    let lower = rel.to_ascii_lowercase();
    BUNDLED_VIDEO_EXTS.iter().any(|ext| lower.ends_with(ext))
}

fn is_bundled_font_asset(name: &str) -> bool {
    let Some(rel) = valid_bundled_asset_rel(name) else {
        return false;
    };
    let lower = rel.to_ascii_lowercase();
    BUNDLED_FONT_EXTS.iter().any(|ext| lower.ends_with(ext))
}

/// Verify a hybrid or embedded-world APK end to end using live SDK tools.
pub fn verify_hybrid_apk(options: &HybridVerifyOptions) -> Result<HybridSizes> {
    let expected = resolve_expectations(options)?;
    let workspace = expected
        .world
        .is_some()
        .then(crate::workspace)
        .transpose()?;
    let sdk = Sdk::for_verification(workspace.as_deref())?;
    let bytes = fs::read(&options.apk)
        .map_err(|e| format!("read staged APK {}: {e}", options.apk.display()))?;
    let scratch = tempfile::tempdir().map_err(|e| format!("create verify scratch dir: {e}"))?;
    let tools = LiveTools {
        sdk: &sdk,
        workspace: workspace.as_deref(),
        apk: &options.apk,
        scratch: scratch.path(),
    };
    verify_hybrid_with(&bytes, options, &expected, &tools)
}

/// Core Stage 1 + Stage 2 verifier decoupled from filesystem/SDK for hostless W1 tests.
pub(crate) fn verify_hybrid_with(
    bytes: &[u8],
    options: &HybridVerifyOptions,
    expected: &HybridExpectation,
    tools: &dyn HybridTools,
) -> Result<HybridSizes> {
    // Stage 1: pre-strip symbol audit on private unstripped .so copies.
    let mut unstripped_android_symbols: Option<String> = None;
    if let Some(unstripped_android) = &options.unstripped_android {
        let symbols = tools.unstripped_symbols(HYBRID_LIB, unstripped_android)?;
        verify::no_driver(&symbols)?;
        check_dynamic_colour_symbols(options.expect_dynamic_colours, &symbols)?;
        unstripped_android_symbols = Some(symbols);
    }
    if let Some(world) = &expected.world {
        if let Some(unstripped_surface) = &options.unstripped_surface {
            let symbols = tools.unstripped_symbols(SURFACE_LIB, unstripped_surface)?;
            no_surface_driver_symbols(&symbols)?;
            no_naga_symbols(&symbols)?;
            check_surface_world_isolation(&world.spec.package, &world.dependencies, &symbols)?;
        }
    } else if options.unstripped_surface.is_some() {
        return Err(
            "non-world hybrid app supplied an unstripped libexact_surface.so; omit world artifacts (P9)".into(),
        );
    }

    // Stage 2: staged signed APK ZIP/ELF/DEX/shader/manifest/signature verification.
    let invalid = "hybrid APK ZIP directory is malformed; rebuild the APK";
    let (directory, mut index, count) =
        directory_in_range(bytes, 4, HYBRID_MAX_ENTRIES).ok_or(invalid)?;
    let block = signature(bytes, index)
        .ok_or("hybrid APK signature block is missing or malformed; sign with apksigner")?;
    let payload_end = index - block;

    let mut seen = HashSet::with_capacity(count);
    let mut core_entries = 0usize;
    let mut bundled_video_total_bytes = 0u64;
    let mut bundled_font_total_bytes = 0u64;
    let mut sizes = HybridSizes {
        apk: bytes.len() as u64,
        signature: block as u64,
        ..HybridSizes::default()
    };
    let mut android_lib: Option<&[u8]> = None;
    let mut surface_lib: Option<&[u8]> = None;
    let mut dex_entries: Vec<(usize, &[u8])> = Vec::new();
    let mut plan_bytes: Option<&[u8]> = None;
    let mut modules: Option<&[u8]> = None;
    let mut resources = crate::native_views::resources::Receipt::default();
    let mut resource_inventory = None;
    let mut library_receipt = None;
    let mut library_assets = std::collections::BTreeMap::new();
    let mut vectors_bytes: Option<&[u8]> = None;
    let mut ibc_bytes: Option<&[u8]> = None;
    let mut launch_exls_bytes: Option<&[u8]> = None;
    let mut world_name_bytes: Option<&[u8]> = None;
    let mut shader_entry: Option<(&str, &[u8])> = None;
    let mut asset_entry: Option<(&str, &[u8])> = None;
    let expected_shader_path = expected
        .world
        .as_ref()
        .map(|w| format!("assets/{}.shaders", w.spec.stem));
    let expected_asset_path = expected
        .world
        .as_ref()
        .map(|w| format!("assets/{}.assets", w.spec.stem));

    for _ in 0..count {
        let central = bytes
            .get(index..directory)
            .filter(|row| row.len() >= 46 && row.starts_with(b"PK\x01\x02"))
            .ok_or(invalid)?;
        if half(central, 8) & 8 != 0 {
            return Err(
                "hybrid APK ZIP data descriptors are unsupported; rebuild with the SDK pipeline"
                    .into(),
            );
        }
        let (item, length) = entry(bytes, payload_end, central).ok_or(invalid)?;
        index += length;
        if !seen.insert(item.name) {
            return Err(format!("duplicate hybrid APK entry {}", item.name));
        }
        let len = item.data.len() as u64;
        match item.name {
            "AndroidManifest.xml" => sizes.resources += len,
            "resources.arsc" => {
                if item.method != 0 {
                    return Err("resources.arsc must be stored uncompressed".into());
                }
                resources.record(&item)?;
                sizes.resources += len;
            }
            "assets/ExactLibraryAssets.json" => {
                if item.method != 0 {
                    return Err("ExactLibraryAssets.json must be uncompressed".into());
                }
                library_receipt = Some(item.data);
                sizes.resources += len;
            }
            "assets/ExactResources.json" => {
                if item.method != 0 {
                    return Err("ExactResources.json must be uncompressed".into());
                }
                resource_inventory = Some(item.data);
                sizes.resources += len;
            }
            name if name.starts_with("res/") => {
                resources.record(&item)?;
                sizes.resources += len;
                continue;
            }
            HYBRID_PLAN => {
                if item.method != 0 {
                    return Err(format!(
                        "{HYBRID_PLAN} must be stored uncompressed (aapt2 -0 .plan)"
                    ));
                }
                if item.data.is_empty() {
                    return Err("assets/app.plan is empty".into());
                }
                plan_bytes = Some(item.data);
                sizes.plan += len;
            }
            HYBRID_ADMISSION => sizes.plan += len,
            HYBRID_VECTORS => {
                if item.method != 0 {
                    return Err(format!(
                        "{HYBRID_VECTORS} must be stored uncompressed (aapt2 -0 .bin)"
                    ));
                }
                if item.data.is_empty() || item.uncompressed_len == 0 {
                    return Err(format!("{HYBRID_VECTORS} is empty"));
                }
                vectors_bytes = Some(item.data);
                sizes.resources += len;
            }
            MODULES => {
                if item.method != 0 || item.data.is_empty() {
                    return Err(format!(
                        "{MODULES} must be nonempty and stored uncompressed"
                    ));
                }
                modules = Some(item.data);
                sizes.plan += len;
            }
            HYBRID_IBC => {
                if item.method != 0 {
                    return Err(format!(
                        "{HYBRID_IBC} must be stored uncompressed (aapt2 -0 .ibc)"
                    ));
                }
                if item.data.is_empty() || item.uncompressed_len == 0 {
                    return Err(format!("{HYBRID_IBC} is empty"));
                }
                exact_js_ibex::verify_ibc_bytes(item.data)
                    .map_err(|e| format!("{HYBRID_IBC} verification failed: {e}"))?;
                ibc_bytes = Some(item.data);
                sizes.plan += len;
            }
            HYBRID_LAUNCH_EXLS => {
                if item.method != 0 {
                    return Err(format!(
                        "{HYBRID_LAUNCH_EXLS} must be stored uncompressed (aapt2 -0 .exls)"
                    ));
                }
                if item.data.is_empty() {
                    return Err(format!("{HYBRID_LAUNCH_EXLS} is empty (violates P9)"));
                }
                launch_exls_bytes = Some(item.data);
                sizes.plan += len;
            }
            HYBRID_FONT_STACKS => {
                if item.method != 0 {
                    return Err(format!(
                        "{HYBRID_FONT_STACKS} must be stored uncompressed (aapt2 -0 .json)"
                    ));
                }
                if item.data.is_empty() || item.uncompressed_len == 0 {
                    return Err(format!("{HYBRID_FONT_STACKS} is empty"));
                }
                let parsed: serde_json::Value = serde_json::from_slice(item.data)
                    .map_err(|e| format!("{HYBRID_FONT_STACKS} is not valid JSON: {e}"))?;
                if !parsed.is_object() {
                    return Err(format!("{HYBRID_FONT_STACKS} must be a JSON object"));
                }
                sizes.resources += len;
            }
            ORIGIN_ASSET => {
                if !expected.allow_cleartext {
                    return Err(format!(
                        "release hybrid APK carries the local-dev origin rewrite {ORIGIN_ASSET}; omit --origin or pass --allow-cleartext for local dev"
                    ));
                }
                sizes.plan += len;
            }
            name if dex_entry_index(name).is_some() => {
                if item.method != 0 {
                    return Err(format!("{name} must be stored uncompressed (zip -0)"));
                }
                sizes.dex += len;
                dex_entries.push((dex_entry_index(name).unwrap(), item.data));
            }
            HYBRID_LIB => {
                if item.method != 0 {
                    return Err(format!("{HYBRID_LIB} must be stored uncompressed (zip -0)"));
                }
                elf(item.data)?;
                sizes.android_library = len;
                android_lib = Some(item.data);
            }
            SURFACE_LIB => {
                if expected.world.is_none() {
                    return Err(format!(
                        "non-world APK leaked {SURFACE_LIB} (violates P9 zero-world isolation)"
                    ));
                }
                if item.method != 0 {
                    return Err(format!(
                        "{SURFACE_LIB} must be stored uncompressed (zip -0)"
                    ));
                }
                elf(item.data)?;
                no_wgsl_payload(item.data)?;
                sizes.surface_library = len;
                surface_lib = Some(item.data);
            }
            WORLD_NAME_ASSET => {
                if expected.world.is_none() {
                    return Err(format!(
                        "non-world APK leaked {WORLD_NAME_ASSET} (violates P9 zero-world isolation)"
                    ));
                }
                if item.method != 0 {
                    return Err(format!("{WORLD_NAME_ASSET} must be stored uncompressed"));
                }
                sizes.plan += len;
                world_name_bytes = Some(item.data);
            }
            name if expected_shader_path.as_deref() == Some(name) => {
                if item.method != 0 {
                    return Err(format!(
                        "{name} must be stored uncompressed (aapt2 -0 .shaders)"
                    ));
                }
                sizes.shaders += len;
                shader_entry = Some((name, item.data));
            }
            name if name.starts_with("assets/") && name.ends_with(".shaders") => {
                return Err(format!(
                    "unexpected shader bundle entry {name} (expected {:?})",
                    expected_shader_path
                ));
            }
            name if expected_asset_path.as_deref() == Some(name) => {
                if item.method != 0 {
                    return Err(format!(
                        "{name} must be stored uncompressed (aapt2 -0 .assets)"
                    ));
                }
                sizes.shaders += len;
                asset_entry = Some((name, item.data));
            }
            name if name.starts_with("assets/") && name.ends_with(".assets") => {
                return Err(format!(
                    "unexpected asset bundle entry {name} (expected {:?})",
                    expected_asset_path
                ));
            }
            name if is_bundled_image_asset(name) => {
                if item.data.is_empty() || item.uncompressed_len == 0 {
                    return Err(format!("bundled image asset {name} is empty"));
                }
                sizes.resources += len;
                continue;
            }
            name if is_bundled_video_asset(name) => {
                if item.method != 0 {
                    return Err(format!(
                        "bundled video asset {name} must be stored uncompressed (aapt2 -0 .mp4 -0 .m4v)"
                    ));
                }
                if item.data.is_empty() || item.uncompressed_len == 0 {
                    return Err(format!("bundled video asset {name} is empty"));
                }
                if len > BUNDLED_VIDEO_MAX_CLIP_BYTES {
                    return Err(format!(
                        "bundled video asset {name} ({len} bytes) exceeds per-clip limit ({BUNDLED_VIDEO_MAX_CLIP_BYTES} bytes)"
                    ));
                }
                bundled_video_total_bytes = bundled_video_total_bytes.saturating_add(len);
                if bundled_video_total_bytes > BUNDLED_VIDEO_MAX_TOTAL_BYTES {
                    return Err(format!(
                        "bundled video assets total ({bundled_video_total_bytes} bytes) exceeds limit ({BUNDLED_VIDEO_MAX_TOTAL_BYTES} bytes)"
                    ));
                }
                sizes.resources += len;
                continue;
            }
            name if is_bundled_font_asset(name) => {
                if item.method != 0 {
                    return Err(format!(
                        "bundled font asset {name} must be stored uncompressed (aapt2 -0 .ttf -0 .otf)"
                    ));
                }
                if item.data.is_empty() || item.uncompressed_len == 0 {
                    return Err(format!("bundled font asset {name} is empty"));
                }
                if len > BUNDLED_FONT_MAX_FILE_BYTES {
                    return Err(format!(
                        "bundled font asset {name} ({len} bytes) exceeds per-file limit ({BUNDLED_FONT_MAX_FILE_BYTES} bytes)"
                    ));
                }
                bundled_font_total_bytes = bundled_font_total_bytes.saturating_add(len);
                if bundled_font_total_bytes > BUNDLED_FONT_MAX_TOTAL_BYTES {
                    return Err(format!(
                        "bundled font assets total ({bundled_font_total_bytes} bytes) exceeds limit ({BUNDLED_FONT_MAX_TOTAL_BYTES} bytes)"
                    ));
                }
                sizes.resources += len;
                continue;
            }
            name if item.method == 0
                && crate::native_views::libraries::is_library_asset(name) =>
            {
                let digest = sha2::Sha256::digest(item.data);
                library_assets.insert(name.to_owned(), format!("{digest:x}"));
                sizes.resources += len;
                continue;
            }
            name => {
                return Err(format!(
                    "unexpected hybrid APK entry {name}; remove v1 META-INF or unallowlisted assets"
                ));
            }
        }
        core_entries += 1;
        if core_entries > HYBRID_MAX_CORE_ENTRIES {
            return Err(format!(
                "hybrid APK has more than {HYBRID_MAX_CORE_ENTRIES} non-image entries; rebuild the APK"
            ));
        }
    }
    if index != directory {
        return Err(invalid.into());
    }
    if !seen.contains("AndroidManifest.xml")
        || !seen.contains("resources.arsc")
        || !seen.contains(HYBRID_PLAN)
        || dex_entries.is_empty()
        || android_lib.is_none()
    {
        return Err("required hybrid APK entries are missing".into());
    }

    resources.verify(resource_inventory, modules)?;
    crate::native_views::libraries::verify_assets(library_receipt, &library_assets)?;

    // Validate canonical contiguous DEX numbering (classes.dex, classes2.dex, ...) and every DEX
    // entry up front, collecting all defined classes (P13 fail-closed).
    dex_entries.sort_by_key(|&(idx, _)| idx);
    for (pos, &(idx, _)) in dex_entries.iter().enumerate() {
        if idx != pos + 1 {
            return Err(
                "hybrid APK DEX entries must be canonical contiguous classes.dex, classes2.dex, ..."
                    .into(),
            );
        }
    }
    let mut dex_classes = HashSet::new();
    for &(_, dex) in &dex_entries {
        game::collect_dex_classes(dex, &mut dex_classes)?;
    }

    crate::native_views::check_release_class(&dex_classes, modules, resource_inventory)?;

    // Fail-closed app.plan / app.ibc / IbexNative DEX & ELF P9 parity.
    let android_exports_raw = tools.exported(HYBRID_LIB, android_lib.unwrap())?;
    let android_exports: HashSet<&str> = android_exports_raw
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    if let Some(vb) = vectors_bytes {
        validate_vectors_bin(vb)?;
    }
    let raw_plan = plan_bytes.ok_or("required hybrid APK entries are missing")?;
    let decoded_plan = exact_plan::Plan::decode(raw_plan)
        .map_err(|e| format!("{HYBRID_PLAN} decode failed: {e}"))?;
    let local_ids = decoded_plan
        .package_extensions()
        .into_values()
        .filter(|id| id.starts_with("local/"))
        .collect::<std::collections::BTreeSet<_>>();
    let mut routes = std::collections::BTreeMap::new();
    let mut local_calls = false;
    let mut local_views = false;
    if let Some(bytes) = modules {
        use exact_module_schema::{local, Target};
        let release: local::Release =
            serde_json::from_slice(bytes).map_err(|e| format!("{MODULES}: {e}"))?;
        let ids = release
            .implementations
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        for entry in &release.surface.entries {
            match entry.symbol_kind.as_str() {
                "operation" | "published-value" | "stream" => local_calls = true,
                "view" => {
                    local_views = true;
                    local_calls |= !entry.view_commands.is_empty();
                }
                _ => return Err(format!("unsupported symbol in {MODULES}")),
            }
        }
        if ids.is_empty() || ids != local_ids || release.target != Target::Android {
            return Err(format!(
                "{MODULES} disagrees with the linked Android providers"
            ));
        }
        if let Some(app) = options.app_dir.as_deref() {
            let expected = local::release(app, &decoded_plan, Target::Android)?;
            if expected.as_deref() != Some(bytes) {
                return Err(format!(
                    "{MODULES} disagrees with current Android provider inputs"
                ));
            }
        }
        routes = release.protocol_routes;
    } else if !local_ids.is_empty() {
        return Err(format!("missing {MODULES} for app-owned providers"));
    } else if let Some(app) = options.app_dir.as_deref() {
        routes = exact_module_schema::local::protocol_routes(app)?;
    }
    crate::native_views::protocol::validate(&decoded_plan, &routes)?;
    if !routes.is_empty() {
        for required in [
            "Java_exact_android_Native_appCreate",
            NATIVE_IN_APP_EXPORT,
            "Java_exact_android_Native_open",
        ] {
            if !android_exports.contains(required) {
                return Err(format!(
                    "Android protocol routes need {required} in {HYBRID_LIB}"
                ));
            }
        }
    }
    {
        let plan = &decoded_plan;
        let needs_vectors = exact_core_link::plan_uses_vectors(plan);
        if needs_vectors {
            let Some(vb) = vectors_bytes else {
                return Err(format!(
                    "plan declares inline <svg> but {HYBRID_VECTORS} is missing"
                ));
            };
            let baked =
                exact_vector::bake(plan).map_err(|e| format!("bake vectors check failed: {e}"))?;
            if vb != baked.as_slice() {
                return Err(format!(
                    "{HYBRID_VECTORS} does not match canonical bake of {HYBRID_PLAN}"
                ));
            }
        } else if vectors_bytes.is_some() {
            return Err(format!(
                "{HYBRID_VECTORS} present on non-vector plan (violates P9)"
            ));
        }
        let needs_ibc = exact_core_plan::has_app_sources(plan);
        let has_ibex_native_class = dex_classes.contains(IBEX_NATIVE_CLASS);
        if needs_ibc {
            let Some(ibc) = ibc_bytes else {
                return Err(format!(
                    "plan declares app sources but {HYBRID_IBC} is missing"
                ));
            };
            exact_js_ibex::IbexAppCarrier::verify_plan_exports(&plan, ibc)
                .map_err(|e| format!("{HYBRID_IBC} export parity failed: {e}"))?;
            if !has_ibex_native_class {
                return Err(format!(
                    "{HYBRID_IBC} is present but DEX is missing {IBEX_NATIVE_CLASS}"
                ));
            }
            if !android_exports.contains(IBEX_NATIVE_STANDALONE_EXPORT) {
                return Err(format!(
                    "{HYBRID_IBC} is present but {HYBRID_LIB} is missing JNI export {IBEX_NATIVE_STANDALONE_EXPORT}"
                ));
            }
            if android_exports.contains(NATIVE_IN_APP_EXPORT)
                && !android_exports.contains(IBEX_NATIVE_IN_APP_EXPORT)
            {
                return Err(format!(
                    "{HYBRID_IBC} is present in a multi-window build but {HYBRID_LIB} is missing JNI export {IBEX_NATIVE_IN_APP_EXPORT}"
                ));
            }
        } else {
            if ibc_bytes.is_some() {
                return Err(format!(
                    "{HYBRID_IBC} present on plan with no app sources (violates P9)"
                ));
            }
            if has_ibex_native_class {
                return Err(format!(
                    "non-ibc APK DEX leaked {IBEX_NATIVE_CLASS} (violates P9)"
                ));
            }
            if let Some(leaked) = android_exports
                .iter()
                .find(|sym| sym.starts_with(IBEX_NATIVE_EXPORT_PREFIX))
            {
                return Err(format!(
                    "non-ibc APK {HYBRID_LIB} leaked JNI export {leaked} (violates P9)"
                ));
            }
        }
    }

    // Fail-closed EXLS v1 validation & P9 zero-launch enforcement (`LLP 1240.002` D3).
    if let Some(exls) = launch_exls_bytes {
        let manifest = exact_loader::exls::decode(exls, plan_bytes, expected.allow_cleartext)
            .map_err(|e| format!("{HYBRID_LAUNCH_EXLS} validation failed: {e}"))?;
        if manifest.pre_url_rows.is_empty() && !manifest.has_route_dependent() {
            return Err(format!(
                "{HYBRID_LAUNCH_EXLS} has zero launch rows (violates P9 zero-cost isolation)"
            ));
        }
    }

    // Dynamic NEEDED and packaged `.dynsym` JNI export checks on stored ELF libraries.
    let android_dyn = tools.needed(HYBRID_LIB, android_lib.unwrap())?;
    check_platform_needed(HYBRID_LIB, &android_dyn)?;
    let android_dynsym = tools.dynamic_symbols(HYBRID_LIB, android_lib.unwrap())?;
    check_dynamic_colour_symbols(options.expect_dynamic_colours, &android_dynsym)?;
    let (mut shipped_has_nv_capability, mut shipped_leaked_nv_symbol) = (false, None::<&str>);
    for (ty, sym) in android_dynsym.lines().filter_map(parse_nm_symbol_line) {
        if sym == NATIVE_VIEW_CAPABILITY_SYMBOL {
            shipped_leaked_nv_symbol.get_or_insert(sym);
            shipped_has_nv_capability |= matches!(ty, 'T' | 'W');
        } else if sym.starts_with("Java_exact_android_ExactNativeViewHost_") {
            shipped_leaked_nv_symbol.get_or_insert(sym);
        }
    }

    // Strict fail-closed DEX class-definition P9 isolation / presence checks.
    let has_world_surface_class = dex_classes.contains(WORLD_SURFACE_CLASS);
    let has_world_glyphs_class = dex_classes.contains(WORLD_GLYPHS_CLASS);
    let has_dynamic_palette_class = dex_classes.contains(DYNAMIC_PALETTE_NATIVE_CLASS);
    let has_dynamic_helper_class = dex_classes.contains(DYNAMIC_PALETTE_HELPER_CLASS);
    if options.expect_dynamic_colours && !has_dynamic_palette_class {
        return Err(format!(
            "dynamic-colour APK DEX is missing {DYNAMIC_PALETTE_NATIVE_CLASS}"
        ));
    }
    if !options.expect_dynamic_colours && (has_dynamic_palette_class || has_dynamic_helper_class) {
        let leaked = if has_dynamic_palette_class {
            DYNAMIC_PALETTE_NATIVE_CLASS
        } else {
            DYNAMIC_PALETTE_HELPER_CLASS
        };
        return Err(format!(
            "non-dynamic-colour APK DEX leaked {leaked} (violates P9 zero-cost isolation)"
        ));
    }

    let uses_calls = local_calls
        || decoded_plan
            .modules
            .iter()
            .any(|row| decoded_plan.str(row.package).starts_with("local/"));
    jni::verify(&decoded_plan, uses_calls, &dex_classes, &android_dynsym)?;
    // Native-view P9 isolation / presence check (LLP 1024).
    let uses_native_views = local_views || exact_core_link::plan_uses_native_views(&decoded_plan);
    if let Some(expected_nv) = options.expect_native_views {
        if uses_native_views != expected_nv {
            return Err(format!(
                "plan native-view usage ({uses_native_views}) disagrees with verify-hybrid expectation ({expected_nv})"
            ));
        }
    }
    let nv_required_classes = [
        NATIVE_VIEW_HOST_CLASS,
        NATIVE_VIEW_MODULE_CLASS,
        NATIVE_VIEW_INSTANCE_CLASS,
        NATIVE_VIEW_EVENTS_CLASS,
        NATIVE_VIEW_CONTAINER_CLASS,
        "exact.android.ExactModuleEntry",
        NATIVE_VIEW_ENTRY_CLASS,
    ];
    if uses_native_views {
        for required in nv_required_classes {
            if !dex_classes.contains(required) {
                return Err(format!("native-view APK DEX is missing {required}"));
            }
        }
        if !shipped_has_nv_capability {
            return Err(format!(
                "native-view {HYBRID_LIB} is missing dynamic export {NATIVE_VIEW_CAPABILITY_SYMBOL}; rebuild with --cfg exact_native_views"
            ));
        }
        if let Some(symbols) = unstripped_android_symbols.as_deref() {
            if !symbols.contains("exact_android::native_views::") {
                return Err(
                    "native-view libexact_android.so is missing exact_android::native_views symbols; rebuild with --cfg exact_native_views"
                        .into(),
                );
            }
        }
    } else {
        let leaked = dex_classes.iter().find(|c| {
            // The public API archive is shared with call-only Kotlin libraries.
            if uses_calls
                && [
                    "exact.android.ExactModule",
                    "exact.android.ExactModuleEntry",
                    "exact.android.ExactModuleContext",
                    "exact.android.ExactTicket",
                    "exact.android.ExactFrameTick",
                    "exact.android.ExactNativeFactory",
                    "exact.android.ExactNativeApiKt",
                    NATIVE_VIEW_INSTANCE_CLASS,
                    NATIVE_VIEW_EVENTS_CLASS,
                ]
                .iter()
                .any(|f| {
                    c.strip_prefix(f)
                        .is_some_and(|s| s.is_empty() || s.starts_with('$'))
                })
            {
                return false;
            }
            [
                NATIVE_VIEW_HOST_CLASS,
                NATIVE_VIEW_MODULE_CLASS,
                NATIVE_VIEW_INSTANCE_CLASS,
                NATIVE_VIEW_EVENTS_CLASS,
                NATIVE_VIEW_CONTAINER_CLASS,
                NATIVE_VIEW_ENTRY_CLASS,
                "exact.android.ExactNativeViewHostStubKt",
                "exact.android.ExactModuleEntry",
                "exact.android.ExactModuleContext",
                "exact.android.ExactTicket",
                "exact.android.ExactFrameTick",
                "exact.android.ExactNativeFactory",
                "exact.android.ExactNativeApiKt",
                "exact.android.ExactNativeViewHostKt",
                "exact.android.ExactNativeViewWireKt",
                "exact.android.NativeViewGeometryKt",
                "exact.android.NativeViewBackdropKt",
                "exact.android.NativeViewSpec",
                "exact.android.SharedNativeModuleState",
                "exact.android.NativeViewProjection",
                "exact.android.ParsedNativeViewTail",
                "exact.android.NativeAffine2D",
                "exact.android.NativeContainerAxMode",
                "exact.android.BackdropClipOutScratch",
                "exact.android.SceneOverflowIndex",
                "exact.android.OcclusionSyncCache",
                "exact.android.OcclusionSyncCacheKt",
            ]
            .iter()
            .any(|f| {
                c.strip_prefix(f)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('$'))
            })
        });
        if let Some(leaked) = leaked {
            return Err(format!(
                "non-native-view APK DEX leaked {leaked} (violates P9 zero-native-view isolation)"
            ));
        }
        if let Some(leaked_sym) = shipped_leaked_nv_symbol {
            return Err(format!(
                "non-native-view {HYBRID_LIB} leaked dynamic symbol {leaked_sym} (violates P9 zero-native-view isolation)"
            ));
        }
        if let Some(symbols) = unstripped_android_symbols.as_deref() {
            if symbols.contains("exact_android::native_views::") {
                return Err(
                    "non-native-view libexact_android.so leaked exact_android::native_views symbols (violates P9 zero-native-view isolation)"
                        .into(),
                );
            }
        }
    }

    if let Some(source) = &expected.world {
        let world = &source.spec.stem;
        let package = &source.spec.package;
        let surf =
            surface_lib.ok_or_else(|| format!("world app {world:?} is missing {SURFACE_LIB}"))?;
        let surf_dyn = tools.needed(SURFACE_LIB, surf)?;
        check_platform_needed(SURFACE_LIB, &surf_dyn)?;
        let raw_name = world_name_bytes
            .ok_or_else(|| format!("world app {world:?} is missing {WORLD_NAME_ASSET}"))?;
        let actual_world = std::str::from_utf8(raw_name)
            .map_err(|_| format!("{WORLD_NAME_ASSET} is not valid UTF-8"))?
            .trim();
        if actual_world != world {
            return Err(format!(
                "{WORLD_NAME_ASSET} contains {actual_world:?}, expected {world:?}"
            ));
        }
        let (shader_name, shader_bytes) =
            shader_entry.ok_or_else(|| format!("{package} is missing assets/{world}.shaders"))?;
        game::shader_bundle(shader_name, shader_bytes).map_err(|e| format!("{package}: {e}"))?;
        if (source.baker == Baker::Assets) != asset_entry.is_some() {
            return Err(format!(
                "{package}: assets/{world}.assets must match [package.metadata.exact.world].assets"
            ));
        }
        if let Some((asset_name, asset_bytes)) = asset_entry {
            game::asset_bundle(asset_name, asset_bytes)?;
        }
        tools
            .verify_shader_bundle(source, shader_name, shader_bytes, asset_entry)
            .map_err(|e| format!("{package}: {e}"))?;
        if !has_world_surface_class {
            return Err(format!(
                "world app {world:?} DEX is missing {WORLD_SURFACE_CLASS}"
            ));
        }
    } else if has_world_surface_class {
        return Err(format!(
            "non-world APK DEX leaked {WORLD_SURFACE_CLASS} (violates P9 zero-world isolation)"
        ));
    } else if has_world_glyphs_class {
        return Err(format!(
            "non-world APK DEX leaked {WORLD_GLYPHS_CLASS} (violates P9 zero-world isolation)"
        ));
    }

    // Cryptographic signature, alignment, badging, extractNativeLibs, and cleartext policy.
    let (badge, tree) = tools.inspect()?;
    launchable(
        &badge,
        &expected.package,
        expected.min_sdk,
        TARGET_SDK,
        HYBRID_ACTIVITY,
    )?;
    native_extraction(&tree)?;
    check_cleartext(&tree, expected.allow_cleartext)?;
    crate::activity::verify_orientation(&tree, HYBRID_ACTIVITY, options.app_dir.as_deref())?;
    crate::native_views::protocol::verify(&tree, HYBRID_ACTIVITY, routes)?;

    let accounted = sizes.android_library
        + sizes.surface_library
        + sizes.dex
        + sizes.resources
        + sizes.plan
        + sizes.shaders
        + sizes.signature;
    sizes.zip_overhead = sizes.apk.checked_sub(accounted).ok_or(invalid)?;
    Ok(sizes)
}

fn validate_vectors_bin(bytes: &[u8]) -> Result<()> {
    if bytes.len() < 4 {
        return Err(format!("{HYBRID_VECTORS} is truncated"));
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    if count == 0 {
        return Err(format!("{HYBRID_VECTORS} has zero records (violates P9)"));
    }
    let mut at = 4usize;
    let mut sites = HashSet::new();
    for _ in 0..count {
        let Some(hdr) = bytes.get(at..at + 8) else {
            return Err(format!("{HYBRID_VECTORS} is truncated"));
        };
        let site = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        at += 8;
        if len == 0 {
            let Some(alias_b) = bytes.get(at..at + 4) else {
                return Err(format!("{HYBRID_VECTORS} alias is truncated"));
            };
            let alias = u32::from_le_bytes(alias_b.try_into().unwrap());
            if !sites.contains(&alias) {
                return Err(format!(
                    "{HYBRID_VECTORS} has unresolved alias {site} -> {alias}"
                ));
            }
            at += 4;
        } else {
            let end = at
                .checked_add(len)
                .filter(|&e| e <= bytes.len())
                .ok_or_else(|| format!("{HYBRID_VECTORS} record is truncated"))?;
            at = end;
        }
        if !sites.insert(site) {
            return Err(format!("duplicate site {site} in {HYBRID_VECTORS}"));
        }
    }
    if at != bytes.len() {
        return Err(format!("{HYBRID_VECTORS} has trailing bytes"));
    }
    Ok(())
}
