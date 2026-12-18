//! Link app-owned Android providers from the resolved plan (LLP 1172.008.003 D2–D3).
//! Kotlin checks the generated references against isolated provider sources.
use crate::Result;
use exact_module_schema::{local, BundleContribution, ModuleSchema, Target, TypeRef};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;

const API: &str = "package exact.android.app\n\nimport exact.android.*\n\n";

fn package(id: &str) -> Result<String> {
    Ok(local::kotlin_package(local::slug(id)?))
}

fn kotlin_type(t: &TypeRef) -> Result<String> {
    use TypeRef::*;
    Ok(match t {
        Unit => "Unit".into(),
        Bool => "Boolean".into(),
        Int { .. } => "Long".into(),
        Float { .. } => "Double".into(),
        String { .. } => "String".into(),
        Bytes { .. } => "ByteArray".into(),
        Option { inner } => {
            if matches!(**inner, Option { .. }) {
                return Err("Android providers cannot distinguish nested options".into());
            }
            format!("{}?", kotlin_type(inner)?)
        }
        List { item, .. } => format!("List<{}>", kotlin_type(item)?),
        Named { name } => format!("`{name}`"),
        Handle { .. } => return Err("Android local calls cannot encode handles".into()),
    })
}

fn bound(max: Option<u32>) -> i32 {
    max.and_then(|v| i32::try_from(v).ok()).unwrap_or(i32::MAX)
}

/// Emit typed Kotlin expressions instead of converting through a dynamically typed map.
fn codec(t: &TypeRef, value: Option<&str>, depth: usize) -> String {
    let item_var = format!("item{depth}");
    match t {
        TypeRef::Option { inner } => match value {
            Some(v) => format!(
                "out.option({v}) {{ {item_var} -> {} }}",
                codec(inner, Some(&item_var), depth + 1)
            ),
            None => format!("args.option {{ {} }}", codec(inner, None, depth + 1)),
        },
        TypeRef::List { item, max_len } => match value {
            Some(v) => format!(
                "out.list({v}, {}) {{ {item_var} -> {} }}",
                bound(*max_len),
                codec(item, Some(&item_var), depth + 1)
            ),
            None => format!(
                "args.list({}) {{ {} }}",
                bound(*max_len),
                codec(item, None, depth + 1)
            ),
        },
        TypeRef::Named { name } => match value {
            Some(v) => format!("put_{name}(out, {v})"),
            None => format!("get_{name}(args)"),
        },
        _ => {
            let method = match t {
                TypeRef::Unit => "unit",
                TypeRef::Bool => "boolean",
                TypeRef::Int { .. } => "integer",
                TypeRef::Float { .. } => "number",
                TypeRef::String { .. } => "text",
                TypeRef::Bytes { .. } => "bytes",
                _ => unreachable!("non-scalar type"),
            };
            match value {
                Some(v) => format!("out.{method}({v})"),
                None => format!("args.{method}()"),
            }
        }
    }
}

fn bindings(schema: &ModuleSchema, names: &BTreeSet<&str>) -> Result<String> {
    let pkg = package(&schema.package_id)?;
    let mut src = format!("package {pkg}\n\nimport exact.android.ExactModuleContext\nimport exact.android.ExactCommand\nimport exact.android.app.Arguments\nimport exact.android.app.Answer\n\n");
    for shape in &schema.shapes {
        let name = &shape.name;
        let count = shape.fields.len();
        let mut fields = Vec::new();
        let mut read = Vec::new();
        let mut write = Vec::new();
        let mut wire_fields = shape.fields.iter().collect::<Vec<_>>();
        wire_fields.sort_by_key(|f| &f.name);
        for f in wire_fields {
            fields.push(format!("val `{}`: {}", f.name, kotlin_type(&f.ty)?));
            read.push(codec(&f.ty, None, 0));
            write.push(codec(&f.ty, Some(&format!("v.`{}`", f.name)), 0));
        }
        let class = if fields.is_empty() {
            "class"
        } else {
            "data class"
        };
        src.push_str(&format!(
            "{class} `{name}`({})\nprivate fun get_{name}(args: Arguments) = args.record({count}) {{ `{name}`({}) }}\nprivate fun put_{name}(out: Answer, v: `{name}`) = out.record({count}) {{\n    {}\n}}\n",
            fields.join(", "), read.join(", "), write.join("\n    ")
        ));
    }
    src.push_str("internal suspend fun invokeExact(context: ExactModuleContext, operation: String, bytes: ByteArray, command: ExactCommand, emit: suspend (ByteArray, Boolean) -> Unit): ByteArray {\n    val args = Arguments(bytes)\n    val out = Answer()\n    when (operation) {\n");
    for name in names {
        let mut command = None;
        let (args, result) = if let Some(op) = schema.operations.iter().find(|op| &op.name == name)
        {
            (op.args.clone(), op.result.clone())
        } else if let Some(value) = schema
            .published_values
            .iter()
            .find(|value| &value.name == name)
        {
            (Vec::new(), value.ty.clone())
        } else if let Some(stream) = schema.streams.iter().find(|s| &s.name == name) {
            let encode = codec(&stream.item, Some("sample"), 0);
            let latest = matches!(
                stream.contract,
                exact_module_schema::StreamContract::LatestValue { .. }
            );
            command = Some(format!("{pkg}.`{name}`(context) {{ sample: {} ->\n            val out = Answer()\n            {encode}\n            emit(out.finish(), {latest})\n        }}", kotlin_type(&stream.item)?));
            (Vec::new(), stream.item.clone())
        } else if let Some((view, operation)) = name.split_once('.') {
            let cmd = schema
                .views
                .iter()
                .find(|v| v.name == view)
                .and_then(|v| v.commands.iter().find(|c| c.name == operation))
                .ok_or_else(|| format!("{} has no command {name}", schema.package_id))?;
            let mut fields = cmd.args.clone();
            let tag = local::view_tag(&schema.package_id, view);
            let pairs = fields
                .iter()
                .enumerate()
                .map(|(i, f)| format!("\"{}\" to a{i}", f.name))
                .collect::<Vec<_>>()
                .join(", ");
            command = Some(format!(
                "command(\"{tag}\", a{}, \"{operation}\", mapOf({pairs}))",
                fields.len()
            ));
            fields.push(exact_module_schema::FieldDecl {
                name: "target".into(),
                ty: TypeRef::String { max_bytes: None },
                optional: false,
                doc: String::new(),
            });
            (fields, TypeRef::Unit)
        } else {
            return Err(format!(
                "{} has no Android operation {name}",
                schema.package_id
            ));
        };
        src.push_str(&format!(
            "        \"{name}\" -> {{\n            args.start({})\n",
            args.len()
        ));
        let mut params = vec!["context".to_string()];
        // Contract lowers keyword arguments to one record, ordered by public field name.
        let mut wire = args.iter().enumerate().collect::<Vec<_>>();
        wire.sort_by_key(|(_, f)| &f.name);
        for (i, f) in wire {
            src.push_str(&format!(
                "            val a{i}: {} = {}\n",
                kotlin_type(&f.ty)?,
                codec(&f.ty, None, 0)
            ));
        }
        params.extend((0..args.len()).map(|i| format!("a{i}")));
        let invoke = command.unwrap_or_else(|| format!("{pkg}.`{name}`({})", params.join(", ")));
        src.push_str(&format!(
            "            args.end()\n            val value: {} = {invoke}\n            {}\n        }}\n",
            kotlin_type(&result)?, codec(&result, Some("value"), 0)
        ));
    }
    src.push_str(
        "        else -> error(\"Unknown local operation\")\n    }\n    return out.finish()\n}\n",
    );
    Ok(src)
}

fn write(dir: &Path, name: &str, src: &str) -> Result<()> {
    fs::write(dir.join(name), src).map_err(|e| format!("staging {name}: {e}"))
}

fn needs_window_extensions(plan: &exact_plan::Plan) -> bool {
    use exact_plan::{bytecode::instructions, BindingKind, Opcode, StrId};

    if !plan.route_splits.is_empty() {
        return true;
    }
    let reads_fold = |id| {
        matches!(
            plan.str(plan.field(id).name),
            "devicePosture"
                | "horizontalViewportSegments"
                | "verticalViewportSegments"
                | "segments"
        )
    };
    if plan.resources.iter().any(|res| {
        plan.str(res.source) == "exactViewport" && plan.type_(res.ty).fields.iter().any(reads_fold)
    }) {
        return true;
    }

    // A style can interpolate a live value into a segment length. Follow its
    // inputs so a literal in a label alone never opts the app in.
    let mut pending: Vec<_> = plan
        .bindings
        .iter()
        .filter(|b| b.kind == BindingKind::Style)
        .map(|b| b.expr)
        .collect();
    let mut seen = HashSet::new();
    while let Some(code) = pending.pop() {
        if !seen.insert(code) {
            continue;
        }
        for ins in instructions(plan.code(code)).flatten() {
            let id = ins.args[0] as u32;
            match ins.op {
                Opcode::Str if plan.str(StrId(id)).contains("viewport-segment-") => return true,
                Opcode::LoadDerive => pending.push(plan.derives[id as usize].body),
                Opcode::LoadSlot => pending.push(plan.slots[id as usize].init),
                _ => {}
            }
        }
    }
    false
}

/// Stage a fresh directory outside the app. Publish it only after every provider passed.
pub fn stage_android_native_views(
    plan: &exact_plan::Plan,
    app: &Path,
    out: &Path,
) -> Result<usize> {
    let packages = plan.package_extensions();
    let mut providers = String::new();
    let mut views = String::new();
    let mut calls = String::new();
    let mut presentations = String::new();
    let mut destroy = String::new();
    let mut sources = 0;
    let has_views = exact_core_link::plan_uses_native_views(plan);
    let routes = local::protocol_routes(app)?;
    let orientation = crate::activity::orientation(app)?;
    protocol::validate(plan, &routes)?;
    let has_local = packages.values().any(|id| id.starts_with("local/"));
    let folds = needs_window_extensions(plan);
    if !has_views && !has_local && routes.is_empty() && orientation.is_none() && !folds {
        return Ok(0);
    }
    let root = app.canonicalize().map_err(|e| e.to_string())?;
    let parent = out
        .parent()
        .ok_or("missing staging parent")?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if parent.starts_with(&root) || out.symlink_metadata().is_ok() {
        return Err("Android staging requires a fresh directory outside the app".into());
    }
    let tmp = tempfile::tempdir_in(&parent).map_err(|e| e.to_string())?;
    let dir = tmp.path();
    let mut permissions = BTreeSet::new();
    let mut libraries = libraries::Libraries::default();
    for (idx, (&ext, &id)) in packages.iter().enumerate() {
        if !id.starts_with("local/") {
            continue;
        }
        if ext != id {
            return Err(format!("invalid local Android binding for {id}"));
        }
        let mut schema = local::load(&root, id, Target::Android)?;
        let module = root.join("modules").join(local::slug(id)?);
        let pkg = package(id)?;
        let paths = schema.slices[0]
            .adapter_sources(Target::Android)
            .ok_or_else(|| format!("missing Android source for {id}"))?;
        for path in paths {
            let src =
                fs::read_to_string(module.join(path)).map_err(|e| format!("{id}/{path}: {e}"))?;
            write(dir, &format!("provider_{idx}_{sources}.kt"), &src)?;
            sources += 1;
        }
        let approved = libraries.stage(&root, &module, dir, &mut schema)?;
        for op in schema
            .operations
            .iter()
            .filter(|op| op.requires_user_activation)
        {
            let names = approved
                .iter()
                .map(|p| format!("\"{p}\""))
                .collect::<Vec<_>>()
                .join(", ");
            presentations.push_str(&format!(
                "        \"{id}/{}\" -> setOf<String>({names})\n",
                op.name
            ));
        }
        permissions.extend(approved);
        // A selected slice grants updates the whole public surface recorded in the APK.
        let mut operations = schema
            .operations
            .iter()
            .map(|op| op.name.clone())
            .chain(schema.published_values.iter().map(|v| v.name.clone()))
            .chain(schema.streams.iter().map(|s| s.name.clone()))
            .collect::<BTreeSet<_>>();
        for view in &schema.views {
            let tag = local::view_tag(id, &view.name);
            views.push_str(&format!(
                "            \"{tag}\" to ExactNativeFactory.bind(m{idx}, \"{}\"),\n",
                view.name
            ));
            for command in &view.commands {
                operations.insert(format!("{}.{}", view.name, command.name));
            }
        }
        if !schema.views.is_empty() {
            providers.push_str(&format!(
                "        private val m{idx} = lazy<ExactModule> {{ {pkg}.exactModule(context) }}\n"
            ));
            destroy.push_str(&format!("            if (m{idx}.isInitialized()) runCatching {{ m{idx}.value.destroy() }}\n"));
        }
        if !operations.is_empty() {
            let names = operations.iter().map(String::as_str).collect();
            let src = bindings(&schema, &names)?;
            write(dir, &format!("bindings_{idx}.kt"), &src)?;
            calls.push_str(&format!(
                "        \"{id}\" -> {pkg}.invokeExact(context, operation, arguments, command) {{ bytes, latest -> emitSample(context, bytes, latest) }}\n"
            ));
        }
    }
    if has_views && views.is_empty() {
        return Err("A native view tag alone has no Android implementation. Import the view from local/<slug> and add its provider under modules/<slug>/android/".into());
    }
    if !views.is_empty() {
        write(dir, "nv_entry.kt", &format!(
            "{API}class GeneratedExactModuleEntry : ExactModuleEntry {{\n    override fun create(context: ExactModuleContext) = object : ExactModule(context) {{\n{providers}        override val views = mapOf(\n{views}        )\n        override fun destroy() {{\n{destroy}        }}\n    }}\n}}\n"
        ))?;
    }
    if !calls.is_empty() {
        write(dir, "LocalValues.kt", include_str!("LocalValues.kt"))?;
        write(dir, "calls.kt", &format!("{API}class GeneratedLocalCalls : ExactOperationEntry {{\n    override fun presentation(packageId: String, operation: String): Set<String>? = when (\"$packageId/$operation\") {{\n{presentations}        else -> null\n    }}\n    override suspend fun invoke(context: ExactModuleContext, packageId: String, operation: String, arguments: ByteArray, command: ExactCommand): ByteArray = when (packageId) {{\n{calls}        else -> error(\"Unknown local package\")\n    }}\n}}\n"))?;
    }
    if has_local && views.is_empty() && calls.is_empty() {
        return Err("no supported Android call or view for the selected local package".into());
    }
    let mut contributions = permissions
        .into_iter()
        .map(|name| BundleContribution::AndroidPermission { name })
        .collect::<Vec<_>>();
    if folds {
        contributions.push(BundleContribution::AndroidManifestFragment {
            path: "src/native_views/window-extensions.xml".into(),
            xml: include_str!("native_views/window-extensions.xml").into(),
        });
    }
    let base = include_str!("../../hybrid/app/src/main/AndroidManifest.xml");
    let mut manifest =
        exact_module_schema::android::assemble_android_manifest(base, &contributions)?;
    if let Some((name, _)) = orientation {
        let launch = r#"android:name="exact.android.ExactActivity""#;
        let (before, after) = manifest
            .split_once(launch)
            .ok_or("missing Android launch activity")?;
        manifest = format!(r#"{before}{launch} android:screenOrientation="{name}"{after}"#);
        if name == "nosensor" {
            write(dir, "natural-orientation", "")?;
        }
    }
    let manifest = protocol::stage(dir, manifest, &routes)?;
    write(dir, "AndroidManifest.xml", &manifest)?;
    if has_local {
        let release = local::release(&root, plan, Target::Android)?
            .ok_or("missing release record for local Android providers")?;
        let inventory = libraries.resources.link(dir, &release)?;
        libraries.write_assets(dir)?;
        let marker = release_class(&release, inventory.as_deref());
        write(
            dir,
            "release.kt",
            &format!("package exact.android.app\n\ninternal class {marker}\n"),
        )?;
        fs::write(dir.join("ExactModules.json"), release).map_err(|e| e.to_string())?;
    }
    fs::rename(dir, out).map_err(|e| format!("cannot publish Android sources: {e}"))?;
    Ok(sources)
}

// The APK must contain the carrier compiled for these native inputs, even when a
// previous build used the same provider package and the same Kotlin entry names.
const RELEASE_CLASS: &str = "ExactModuleRelease_";

fn release_class(release: &[u8], resources: Option<&[u8]>) -> String {
    let mut hash = Sha256::new();
    hash.update(release);
    hash.update([0]);
    hash.update(resources.unwrap_or_default());
    format!("{RELEASE_CLASS}{:x}", hash.finalize())
}

pub(crate) fn check_release_class(
    classes: &HashSet<String>,
    release: Option<&[u8]>,
    resources: Option<&[u8]>,
) -> Result<()> {
    let expected = release.map(|bytes| release_class(bytes, resources));
    let mut markers = classes
        .iter()
        .filter_map(|name| name.strip_prefix("exact.android.app."))
        .filter(|name| name.starts_with(RELEASE_CLASS));
    if markers.next() != expected.as_deref() || markers.next().is_some() {
        return Err(
            "Android provider DEX disagrees with the module release. Rebuild the app.".into(),
        );
    }
    Ok(())
}

mod gradle;
pub(crate) mod libraries;
pub(crate) mod protocol;
pub(crate) mod resources;

#[cfg(test)]
mod sdk_tests;
