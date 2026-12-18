use super::{
    gradle,
    resources::{Archive, Resources},
};
use crate::Result;
use exact_module_schema::{local, ModuleSchema};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Deserialize)]
struct Pin {
    module: String,
    version: String,
    digest: String,
    via: String,
}

#[derive(Deserialize)]
struct Contribution {
    names: Vec<String>,
    pins: Vec<Pin>,
    archives: Vec<Archive>,
    assets: BTreeMap<String, String>,
    dropped: Vec<String>,
}

#[derive(Default)]
pub(super) struct Libraries {
    pins: BTreeMap<String, Pin>,
    pub(super) resources: Resources,
    /// SHA-256 of each library asset by APK path, staged under `library/`.
    assets: BTreeMap<String, String>,
}

impl Libraries {
    fn merge(&mut self, package: &str, mut pin: Pin) -> Result<()> {
        pin.via = format!("{package} -> {}", pin.via);
        if let Some(first) = self.pins.get(&pin.module) {
            if first.version != pin.version || first.digest != pin.digest {
                return Err(format!(
                    "conflicting Android SDK pins for {}: {} ({} sha256 {}) and {} ({} sha256 {})",
                    pin.module,
                    first.via,
                    first.version,
                    first.digest,
                    pin.via,
                    pin.version,
                    pin.digest
                ));
            }
        } else {
            self.pins.insert(pin.module.clone(), pin);
        }
        Ok(())
    }

    /// Keep XML and ZIP inspection on the same Python runtime as the Android builder.
    /// Only validated library files reach the resource compiler and DEX graph.
    pub(super) fn stage(
        &mut self,
        app: &Path,
        module: &Path,
        out: &Path,
        schema: &mut ModuleSchema,
    ) -> Result<Vec<String>> {
        let id = &schema.package_id;
        let android = module.join("android");
        let sdk = android.join("SDK");
        let inputs = local::inputs(app, id)?;
        let artifacts: Vec<_> = inputs
            .iter()
            .filter(|p| {
                p.parent() == Some(android.as_path()) && p.extension().is_some_and(|s| s != "kt")
            })
            .collect();
        let has_sdk = inputs.iter().any(|p| p.starts_with(&sdk));
        if artifacts.is_empty() && !has_sdk {
            return Ok(Vec::new());
        }
        let scratch = tempfile::tempdir_in(out).map_err(|e| e.to_string())?;
        if has_sdk {
            gradle::resolve(&sdk, &inputs, scratch.path()).map_err(|e| format!("{id}: {e}"))?;
        }
        let output = std::process::Command::new("python3")
        .args([
            "-I",
            "-c",
            r#"
from pathlib import Path
import hashlib, io, json, os, re, sys, zipfile
import xml.etree.ElementTree as ET

out = Path(sys.argv[1])
scratch = Path(sys.argv[2])
names = set()
pins = []
archives = []
assets = {}
dropped = []
android = '{http://schemas.android.com/apk/res/android}'
# Names the host writes under assets/; a library asset may not replace one.
reserved = re.compile(r'(?:app\.plan.*|app\.ibc|launch\.exls|vectors\.bin|font-stacks\.json|world\.name|exact-origin\.txt|Exact[A-Za-z]*\.json|app_assets/.*|.*\.shaders|.*\.assets)')

# A dependency's components, optional features, permission declarations and
# placeholder permissions are left out of the app manifest; its literal permissions
# still need approval in app.json.
def library_node(owner, node):
    name = node.get(android+'name', '')
    if node.tag == 'uses-permission' and re.fullmatch('[a-zA-Z_][a-zA-Z_0-9.]+', name):
        names.add(name)
        return
    optional = node.tag == 'uses-feature' and node.get(android+'required') == 'false'
    placeholder = node.tag == 'uses-permission' and name.startswith('${')
    if optional or placeholder or node.tag in ('permission', 'application', 'queries'):
        dropped.append(owner + ': <' + node.tag + ' ' + name + '>')
        return
    raise ValueError(owner + ': unsupported Android contribution: ' + node.tag)

def manifest(data, owner=None):
    root = ET.fromstring(data)
    if root.tag != 'manifest':
        raise ValueError('expected Android manifest')
    unsupported = set(root.attrib) - {'package', android+'versionCode', android+'versionName'}
    if unsupported:
        raise ValueError('unsupported Android manifest attributes: ' + str(sorted(unsupported)))
    for node in root:
        sdk = {android+'minSdkVersion'} | ({android+'targetSdkVersion'} if owner else set())
        if node.tag == 'uses-sdk' and set(node.attrib) <= sdk and int(node.get(android+'minSdkVersion','1')) <= 29:
            continue
        if owner:
            library_node(owner, node)
            continue
        if len(node):
            raise ValueError('unsupported Android contribution: ' + node.tag)
        if node.tag == 'uses-permission' and set(node.attrib) == {android+'name'}:
            name = node.get(android+'name')
            if not re.fullmatch('[a-zA-Z_][a-zA-Z_0-9.]+', name):
                raise ValueError('expected a literal permission name')
            names.add(name)
        elif node.tag != 'application' or node.attrib:
            raise ValueError('unsupported Android contribution: ' + node.tag)

def resources(z, path, data):
    entries = [e for e in z.infolist() if e.filename.startswith('res/') and not e.is_dir()]
    if not entries:
        return
    namespace = ET.fromstring(z.read('AndroidManifest.xml')).get('package','')
    if not re.fullmatch(r'[a-zA-Z_][a-zA-Z0-9_]*(?:[.][a-zA-Z_][a-zA-Z0-9_]*)+',namespace):
        raise ValueError('expected an Android library package in ' + path.name)
    digest = hashlib.sha256(data).hexdigest()
    archives.append(dict(namespace=namespace,digest=digest,archive=path.name))
    base = out / '.resources' / digest
    if base.exists():
        return
    for e in entries:
        name = e.filename
        if not re.fullmatch(r'res/(?:values|anim|animator|color|drawable|font|interpolator|layout|menu|mipmap|navigation|raw|transition|xml)(?:-[a-zA-Z0-9_+-]+)?/[a-zA-Z0-9_+-]+(?:[.]9)?[.](?:xml|png|jpg|jpeg|webp|gif|ttf|otf|json|txt|ogg|wav|mp3)', name):
            raise ValueError('unsupported Android resource path: ' + name)
        target = base / name
        target.parent.mkdir(parents=True, exist_ok=True)
        with target.open('xb') as f:
            f.write(z.read(e))

def jar(data, product=False, owner=None):
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        if not any(n.endswith('.class') for n in z.namelist()):
            if product and all(n.startswith('META-INF/') for n in z.namelist()):
                return
            raise ValueError((owner or 'artifact') + ': expected a compiled Android library')
    target = out / (hashlib.sha256(data).hexdigest()+'.jar')
    if not target.exists():
        target.write_bytes(data)

def asset(owner, name, data):
    relative = name[len('assets/'):]
    if not re.fullmatch(r'[a-zA-Z0-9_][a-zA-Z0-9_.-]*(?:/[a-zA-Z0-9_][a-zA-Z0-9_.-]*)*', relative) or reserved.fullmatch(relative):
        raise ValueError(owner + ': unsupported Android library asset: ' + name)
    digest = hashlib.sha256(data).hexdigest()
    target = out / 'library' / name
    if target.exists() and hashlib.sha256(target.read_bytes()).hexdigest() != digest:
        raise ValueError(owner + ': ' + name + ' differs from an asset another library ships')
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(data)
    assets[name] = digest

def stage(path, data, product=False, dependency=False):
    if path.name == 'AndroidManifest.xml':
        manifest(data)
    elif path.suffix == '.jar':
        jar(data, product, path.name if dependency else None)
    elif path.suffix == '.aar':
        with zipfile.ZipFile(io.BytesIO(data)) as z:
            if len(z.namelist()) != len(set(z.namelist())) or 'AndroidManifest.xml' not in z.namelist():
                raise ValueError('expected unique Android library entries and manifest in ' + path.name)
            manifest(z.read('AndroidManifest.xml'), path.name)
            resources(z, path, data)
            for entry in z.infolist():
                n = entry.filename
                if entry.is_dir() or n.startswith('META-INF/') or entry.file_size == 0:
                    continue
                # AIDL sources serve code compiled against the library; the APK needs none.
                if n == 'AndroidManifest.xml' or n.startswith(('res/', 'aidl/')):
                    continue
                elif n == 'classes.jar' or n.startswith('libs/') and n.endswith('.jar'):
                    jar(z.read(entry), product, path.name)
                elif n.startswith('assets/'):
                    asset(path.name, n, z.read(entry))
                elif n == 'proguard.txt':
                    rules = z.read(entry)
                    target = out / 'proguard' / (hashlib.sha256(rules).hexdigest() + '.pro')
                    target.parent.mkdir(exist_ok=True)
                    target.write_bytes(rules)
                elif n not in ('R.txt', 'public.txt', 'lint.jar', 'annotations.zip'):
                    raise ValueError(path.name + ': unsupported Android library contribution: ' + n)
    else:
        raise ValueError('unsupported Android runtime artifact: ' + path.name)

def locked(graph):
    root = ET.parse(scratch/'SDK/gradle/verification-metadata.xml')
    if root.findtext('{*}configuration/{*}verify-metadata') != 'true' or root.find('{*}configuration/{*}trusted-artifacts/{*}trust') is not None:
        raise ValueError('enable verification of all Android SDK dependency metadata')
    hashes = {}
    manifests = set()
    for c in root.findall('{*}components/{*}component'):
        key = (c.get('group') + ':' + c.get('name'), c.get('version'))
        for artifact in c.findall('{*}artifact'):
            name = artifact.get('name')
            digest = artifact.find('{*}sha256')
            if digest is None:
                continue
            hashes[key, name] = digest.get('value')
            if name.endswith(('.module','.pom')):
                manifests.add(key)
    for dep in graph['dependencies']:
        path = Path(dep['file'])
        data = path.read_bytes()
        digest = hashlib.sha256(data).hexdigest()
        key = (dep['module'], dep['version'])
        if key not in manifests or hashes.get((key, path.name)) != digest:
            raise ValueError('expected locked SHA-256 for metadata and binary of ' + dep['via'])
        pins.append(dict(dep, digest=digest))
        if dep['module'] == 'org.jetbrains.kotlin:kotlin-stdlib':
            runtime = os.environ.get('KOTLIN_STDLIB')
            if not runtime or Path(runtime).read_bytes() != data:
                raise ValueError(dep['via'] + ' conflicts with the app Kotlin runtime. Use compileOnly.')
        else:
            stage(path, data, dependency=True)
    product = Path(graph['product'])
    stage(product, product.read_bytes(), True)

for path in map(Path,sys.argv[3:]):
    stage(path, path.read_bytes())
if (scratch/'graph.json').is_file():
    locked(json.loads((scratch/'graph.json').read_text()))
print(json.dumps(dict(names=sorted(names), pins=pins, archives=archives, assets=assets, dropped=dropped)))
"#,
        ])
        .arg(out)
        .arg(scratch.path())
        .args(artifacts)
        .output()
        .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "{}: {}",
                schema.package_id,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let Contribution {
            names,
            pins,
            archives,
            assets,
            dropped,
        } = serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
        for item in dropped {
            eprintln!("{id}: left out of the app manifest: {item}");
        }
        self.assets.extend(assets);
        for pin in pins {
            self.merge(id, pin)?;
        }
        for archive in archives {
            self.resources.add(id, archive)?;
        }
        local::android_permissions(app, schema, &names)?;
        Ok(names)
    }

    /// Writes the receipt the APK verifier checks the staged library assets against.
    pub(super) fn write_assets(&self, dir: &Path) -> Result<()> {
        if self.assets.is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&self.assets).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(LIBRARY_ASSETS), bytes).map_err(|e| e.to_string())
    }
}

/// Receipt of the assets that Android libraries add to the APK.
pub(crate) const LIBRARY_ASSETS: &str = "ExactLibraryAssets.json";

/// Matches the asset paths the staging script admits from a library: plain segments
/// outside `app_assets/`, each starting with a letter, digit or underscore.
pub(crate) fn is_library_asset(name: &str) -> bool {
    name.strip_prefix("assets/").is_some_and(|path| {
        !path.starts_with("app_assets/")
            && path.split('/').all(|part| {
                part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            })
    })
}

/// Checks that the APK's library assets are exactly those its receipt lists, by SHA-256.
pub(crate) fn verify_assets(
    receipt: Option<&[u8]>,
    found: &BTreeMap<String, String>,
) -> Result<()> {
    let listed: BTreeMap<String, String> = match receipt {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|e| format!("{LIBRARY_ASSETS}: {e}"))?,
        None => BTreeMap::new(),
    };
    if let Some(name) = found.keys().find(|name| !listed.contains_key(*name)) {
        return Err(format!(
            "unexpected hybrid APK entry {name}; {LIBRARY_ASSETS} does not list it"
        ));
    }
    if &listed != found {
        return Err(format!(
            "hybrid APK library assets disagree with {LIBRARY_ASSETS}: listed {:?}, found {:?}",
            listed.keys().collect::<Vec<_>>(),
            found.keys().collect::<Vec<_>>()
        ));
    }
    Ok(())
}

#[test]
fn seeded_shared_maven_pins_name_both_import_chains_on_conflict() {
    let mut graph = Libraries::default();
    let pin = |version: &str, digest: &str| Pin {
        module: "example:Leaf".into(),
        version: version.into(),
        digest: digest.into(),
        via: format!("example:Scan:1 -> example:Leaf:{version}"),
    };
    graph.merge("local/one", pin("1", "a")).unwrap();
    graph.merge("local/two", pin("1", "a")).unwrap();
    assert_eq!(graph.pins.len(), 1);
    for conflicting in [pin("2", "a"), pin("1", "b")] {
        let err = graph.merge("local/two", conflicting).unwrap_err();
        assert!(
            err.contains("local/one -> example:Scan:1 -> example:Leaf:1")
                && err.contains("local/two -> example:Scan:1 -> example:Leaf:"),
            "{err}"
        );
    }
}

#[test]
fn library_assets_must_match_their_receipt() {
    let found = BTreeMap::from([("assets/caps.json".to_owned(), "aa".to_owned())]);
    let receipt = br#"{"assets/caps.json":"aa"}"#;
    assert!(verify_assets(Some(receipt), &found).is_ok());
    assert!(verify_assets(None, &BTreeMap::new()).is_ok());
    assert!(verify_assets(None, &found).is_err());
    assert!(verify_assets(Some(br#"{"assets/caps.json":"bb"}"#), &found).is_err());
    assert!(verify_assets(Some(receipt), &BTreeMap::new()).is_err());
}
