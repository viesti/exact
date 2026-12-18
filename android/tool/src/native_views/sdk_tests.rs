use super::stage_android_native_views;
use std::fs;

fn app() -> (tempfile::TempDir, exact_plan::Plan) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    for slug in ["one", "two"] {
        let module = root.join("modules").join(slug);
        fs::create_dir_all(module.join("android/SDK")).unwrap();
        fs::write(
            module.join("module.contract"),
            "module:\n  async read() -> string\n",
        )
        .unwrap();
        fs::write(
            module.join("android/Read.kt"),
            format!("package exact.local.{slug}\n"),
        )
        .unwrap();
        fs::write(
            module.join("android/SDK/build.gradle"),
            "plugins { id 'java-library' }\n",
        )
        .unwrap();
    }
    fs::write(root.join("app.json"), r#"{"app":{"id":"dev.exact.sdk","name":"SDK"},"packages":["local/one","local/two"],"link":["local/one","local/two"]}"#).unwrap();
    fs::write(
        root.join("app.contract"),
        "component App:\n  view:\n    text \"SDK\"\n",
    )
    .unwrap();
    let plan = contract::compile_path(&root.join("app.contract")).unwrap();
    (tmp, plan)
}

#[test]
fn seeded_external_sdk_requires_dependency_locks_before_gradle_runs() {
    let (tmp, plan) = app();
    let root = tmp.path().join("app");
    let out = tmp.path().join("out");
    for expected in ["gradle.lockfile", "gradle/verification-metadata.xml"] {
        let err = stage_android_native_views(&plan, &root, &out).unwrap_err();
        assert!(err.contains("local/one") && err.contains(expected), "{err}");
        assert!(!out.exists());
        fs::write(
            root.join("modules/one/android/SDK/gradle.lockfile"),
            "empty=runtimeClasspath\n",
        )
        .unwrap();
    }
}

use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;

fn run(dir: &Path, name: &str, args: &[&str]) -> Vec<u8> {
    let out = Command::new(name)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn repository(dir: &Path) {
    fs::write(
        dir.join("Leaf.java"),
        "package vendor; public class Leaf { public int code() { return 2; } }",
    )
    .unwrap();
    fs::write(
        dir.join("Scan.java"),
        "package vendor; public class Scan { public Leaf scan() { return new Leaf(); } }",
    )
    .unwrap();
    run(dir, "javac", &["-d", ".", "Leaf.java", "Scan.java"]);
    for name in ["Leaf", "Scan"] {
        run(
            dir,
            "jar",
            &[
                "cf",
                &format!("{name}.jar"),
                &format!("vendor/{name}.class"),
            ],
        );
    }
}

fn sdk(dir: &Path, slug: &str) {
    let sdk = dir.join("app/modules").join(slug).join("android/SDK");
    fs::write(
        sdk.join("settings.gradle"),
        format!("rootProject.name = '{slug}'"),
    )
    .unwrap();
    fs::write(
        sdk.join("build.gradle"),
        format!(
            r#"
plugins {{ id 'java-library' }}
repositories {{ maven {{ url = uri('repo') }} }}
dependencies {{ implementation 'example:Scan:1' }}
tasks.compileJava.doLast {{ new File('{}').append('{slug}') }}
"#,
            dir.join("compiled").display()
        ),
    )
    .unwrap();
    fs::create_dir_all(sdk.join("src/main/java/build")).unwrap();
    fs::write(sdk.join("src/main/java/build/Service.java"), format!("package {slug}.build; public class Service {{ int code() {{ return new vendor.Scan().scan().code(); }} }}")).unwrap();
    let mut verification = String::from(
        r#"<verification-metadata xmlns="https://schema.gradle.org/dependency-verification">
<configuration><verify-metadata>true</verify-metadata><verify-signatures>false</verify-signatures></configuration>
<components>"#,
    );
    for name in ["Leaf", "Scan"] {
        let path = sdk.join(format!("repo/example/{name}/1"));
        fs::create_dir_all(&path).unwrap();
        let dependency = if name == "Scan" {
            "<dependencies><dependency><groupId>example</groupId><artifactId>Leaf</artifactId><version>1</version></dependency></dependencies>"
        } else {
            ""
        };
        let pom = format!("<project><modelVersion>4.0.0</modelVersion><groupId>example</groupId><artifactId>{name}</artifactId><version>1</version>{dependency}</project>");
        verification.push_str(&format!(
            r#"<component group="example" name="{name}" version="1">"#
        ));
        let jar = fs::read(dir.join(format!("{name}.jar"))).unwrap();
        for (ext, data) in [("pom", pom.as_bytes()), ("jar", &jar[..])] {
            let file = format!("{name}-1.{ext}");
            fs::write(path.join(&file), data).unwrap();
            verification.push_str(&format!(
                r#"<artifact name="{file}"><sha256 value="{:x}"/></artifact>"#,
                Sha256::digest(data)
            ));
        }
        verification.push_str("</component>");
    }
    verification.push_str("</components></verification-metadata>");
    fs::create_dir_all(sdk.join("gradle")).unwrap();
    fs::write(sdk.join("gradle/verification-metadata.xml"), verification).unwrap();
    fs::write(
        sdk.join("gradle.lockfile"),
        "example:Leaf:1=runtimeClasspath\nexample:Scan:1=runtimeClasspath\n",
    )
    .unwrap();
}

#[test]
#[ignore = "requires a Gradle and JDK installation"]
fn seeded_gradle_verifies_transitives_and_reuses_unchanged_library_builds() {
    let (tmp, plan) = app();
    let dir = tmp.path();
    let root = dir.join("app");
    repository(dir);
    for slug in ["one", "two"] {
        sdk(dir, slug);
    }
    for (iter, expected) in [("cold", "onetwo"), ("warm", "onetwo")] {
        let out = dir.join(iter);
        assert_eq!(stage_android_native_views(&plan, &root, &out).unwrap(), 2);
        assert_eq!(
            fs::read_dir(&out)
                .unwrap()
                .filter(|p| p
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|s| s == "jar"))
                .count(),
            4
        );
        assert_eq!(fs::read_to_string(dir.join("compiled")).unwrap(), expected);
        assert!(!root.join("modules/one/android/SDK/build").exists());
        assert!(!root.join("modules/one/android/SDK/.gradle").exists());
        fs::write(
            root.join("modules/one/android/Read.kt"),
            "package exact.local.one\n// provider edit\n",
        )
        .unwrap();
    }
    let tampered = root.join("modules/one/android/SDK/repo/example/Leaf/1/Leaf-1.jar");
    fs::copy(dir.join("Scan.jar"), tampered).unwrap();
    let err = stage_android_native_views(&plan, &root, &dir.join("bad")).unwrap_err();
    assert!(
        err.contains("local/one") && err.contains("Leaf") && err.contains("verification"),
        "{err}"
    );
    assert!(!dir.join("bad").exists());
}

fn resource_app() -> (tempfile::TempDir, exact_plan::Plan) {
    let (tmp, plan) = app();
    for slug in ["one", "two"] {
        fs::remove_file(
            tmp.path()
                .join(format!("app/modules/{slug}/android/SDK/build.gradle")),
        )
        .unwrap();
    }
    (tmp, plan)
}

fn aar(root: &Path, owner: &str, namespace: &str, file: &str, value: &str, extra: &str) {
    run(
        &root.join(format!("modules/{owner}/android")),
        "python3",
        &[
            "-I",
            "-c",
            r#"
import sys,zipfile
namespace, path, value, extra = sys.argv[1:]
with zipfile.ZipFile("widgets.aar","w") as z:
    z.writestr("AndroidManifest.xml",'<manifest package="'+namespace+'">'+extra+'</manifest>')
    z.writestr(path, value)
"#,
            namespace,
            file,
            value,
            extra,
        ],
    );
}

#[test]
fn seeded_resource_archives_reject_unsafe_paths_and_conflicting_namespaces() {
    let (tmp, plan) = resource_app();
    let root = tmp.path().join("app");
    let out = tmp.path().join("stage");
    for (file, extra, expected) in [
        ("res/../classes.dex", "", "resource path"),
        ("res/raw/classes.dex", "", "resource path"),
        (
            "res/values/strings.xml",
            r#"<uses-sdk xmlns:android="http://schemas.android.com/apk/res/android" android:minSdkVersion="30"/>"#,
            "unsupported Android contribution",
        ),
        (
            "res/values/one.xml",
            r#"<uses-feature xmlns:android="http://schemas.android.com/apk/res/android" android:name="android.hardware.nfc"/>"#,
            "unsupported Android contribution",
        ),
    ] {
        aar(&root, "one", "example.same", file, "<resources/>", extra);
        let err = stage_android_native_views(&plan, &root, &out).unwrap_err();
        assert!(err.contains("local/one") && err.contains(expected), "{err}");
        assert!(!out.exists());
    }
    for slug in ["one", "two"] {
        aar(
            &root,
            slug,
            "example.same",
            "res/values/one.xml",
            &format!("<resources><string name=\"slot\">{slug}</string></resources>"),
            "",
        );
    }
    let err = stage_android_native_views(&plan, &root, &out).unwrap_err();
    for expected in ["local/one", "local/two", "example.same"] {
        assert!(err.contains(expected), "{err}");
    }
    assert!(!out.exists());
}

#[test]
#[ignore = "requires the Android SDK, aapt2 and javac"]
fn seeded_aapt2_links_resources_once_and_rejects_conflicting_definitions() {
    let (tmp, plan) = resource_app();
    let root = tmp.path().join("app");
    let out = tmp.path().join("stage");
    aar(
        &root,
        "one",
        "example.first",
        "res/values/strings.xml",
        r#"<resources><string name="title">One</string></resources>"#,
        "",
    );
    aar(
        &root,
        "two",
        "example.second",
        "res/values/strings.xml",
        r#"<resources><string name="title">Two</string></resources>"#,
        "",
    );
    let err = stage_android_native_views(&plan, &root, &out).unwrap_err();
    assert!(
        err.contains("local/one") && err.contains("local/two") && err.contains("title"),
        "{err}"
    );
    assert!(!out.exists());
    fs::copy(
        root.join("modules/one/android/widgets.aar"),
        root.join("modules/two/android/widgets.aar"),
    )
    .unwrap();
    fs::rename(
        root.join("modules/one/android/widgets.aar"),
        root.join("modules/one/android/common.aar"),
    )
    .unwrap();
    aar(
        &root,
        "one",
        "example.third",
        "res/layout/card.xml",
        r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/title"/>"#,
        "",
    );
    stage_android_native_views(&plan, &root, &out).unwrap();
    assert!(out.join("resources.zip").is_file());
    let ids = fs::read_to_string(out.join("resource-ids.txt")).unwrap();
    assert_eq!(ids.matches("string/title").count(), 1, "{ids}");
    let files = fs::read_to_string(out.join("ExactResources.json")).unwrap();
    assert!(
        files.contains("res/layout/card.xml") && files.contains("resources.arsc"),
        "{files}"
    );
    run(
        &out,
        "python3",
        &[
            "-I",
            "-c",
            r#"
import glob,zipfile
entries = [name for jar in glob.glob("*.jar") for name in zipfile.ZipFile(jar).namelist()]
assert "example/first/R$string.class" in entries and "example/third/R$layout.class" in entries, entries
"#,
        ],
    );

    // A newly selected SDK can renumber a symbol in an otherwise unchanged SDK.
    // Its public R constant and the final link's stable-id file must move together.
    let title_id = |stage: &std::path::Path| {
        let ids = fs::read_to_string(stage.join("resource-ids.txt")).unwrap();
        let symbol = ids
            .lines()
            .find(|row| row.contains(":string/title "))
            .unwrap();
        let id = u32::from_str_radix(symbol.split_once("0x").unwrap().1, 16).unwrap();
        let result = std::process::Command::new("javap")
            .current_dir(stage)
            .args([
                "-constants",
                "-classpath",
                "resources.jar",
                "example.first.R$string",
            ])
            .output()
            .unwrap();
        let fields = String::from_utf8(result.stdout).unwrap();
        assert!(
            result.status.success() && fields.contains(&format!("title = {id};")),
            "{fields}"
        );
        id
    };
    let old = title_id(&out);
    aar(
        &root,
        "two",
        "example.second",
        "res/values/strings.xml",
        r#"<resources><string name="alphabet">Earlier</string></resources>"#,
        "",
    );
    let shifted = tmp.path().join("shifted");
    stage_android_native_views(&plan, &root, &shifted).unwrap();
    assert_ne!(old, title_id(&shifted));
    assert_ne!(
        files,
        fs::read_to_string(shifted.join("ExactResources.json")).unwrap()
    );
}

#[test]
#[ignore = "requires the Android SDK and aapt2"]
fn seeded_aapt2_packs_one_view_filter_per_custom_scheme() {
    use super::protocol::verify;
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("app.json"),r#"{
        "app":{"id":"dev.exact.orders","name":"Orders"},
        "protocol_handlers":[{"protocol":"orders","url":"/details?url=%s"},{"protocol":"orders+payment","url":"/pay?url=%s"}]
    }"#).unwrap();
    let plan = contract::compile(
        r#"routes nav:
  home "/":
    order "/details"
    payment "/pay"

component App:
  derive link = searchParam(top(nav), "url")
  view:
    column width="env(viewport-segment-width 0 0)":
      text link
"#,
    )
    .unwrap();
    let out = temp.path().join("staged");
    stage_android_native_views(&plan, &app, &out).unwrap();
    let file = out.join("AndroidManifest.xml");
    let xml = fs::read_to_string(&file).unwrap();
    fs::write(file, xml.replace("EXACT_PACKAGE", "dev.exact.orders")).unwrap();

    let aapt = std::env::var("EXACT_AAPT2").unwrap();
    let jar = std::env::var("EXACT_ANDROID_JAR").unwrap();
    run(
        &out,
        &aapt,
        &[
            "link",
            "-I",
            &jar,
            "--manifest",
            "AndroidManifest.xml",
            "-o",
            "app.apk",
        ],
    );
    let dump = run(
        &out,
        &aapt,
        &[
            "dump",
            "xmltree",
            "app.apk",
            "--file",
            "AndroidManifest.xml",
        ],
    );
    let tree = String::from_utf8(dump).unwrap();
    let library = "          E: uses-library ";
    let name = crate::verify::attribute(&tree, library, "name(0x01010003)").unwrap();
    assert!(
        matches!(name.as_slice(), [value] if value.starts_with(r#""androidx.window.extensions""#))
    );
    let required = crate::verify::attribute(&tree, library, "required(0x0101028e)").unwrap();
    assert_eq!(required, ["false"]);

    let expected = exact_module_schema::local::protocol_routes(&app).unwrap();
    verify(&tree, "exact.android.ExactActivity", expected.clone()).unwrap();
    assert!(verify(
        &tree.replace("orders+payment", "undeclared"),
        "exact.android.ExactActivity",
        expected
    )
    .is_err());
}

#[test]
fn seeded_library_assets_and_rules_are_staged_and_components_left_out() {
    let (tmp, plan) = resource_app();
    let root = tmp.path().join("app");
    let out = tmp.path().join("stage");
    let parts = r#"<uses-feature xmlns:android="http://schemas.android.com/apk/res/android" android:name="android.software.companion_device_setup" android:required="false"/><application><activity/></application>"#;
    aar(&root, "one", "example.one", "assets/caps.json", "{}", parts);
    aar(&root, "two", "example.two", "proguard.txt", "-keep class a.B", "");
    stage_android_native_views(&plan, &root, &out).unwrap();
    assert_eq!(fs::read_to_string(out.join("library/assets/caps.json")).unwrap(), "{}");
    let receipt = fs::read_to_string(out.join("ExactLibraryAssets.json")).unwrap();
    assert!(receipt.contains("assets/caps.json"), "{receipt}");
    let rules: Vec<_> = fs::read_dir(out.join("proguard")).unwrap().collect();
    assert_eq!(rules.len(), 1);
    let manifest = fs::read_to_string(out.join("AndroidManifest.xml")).unwrap();
    assert!(!manifest.contains("companion_device_setup") && !manifest.contains("<activity/>"));

    fs::remove_dir_all(&out).unwrap();
    for (file, expected) in [
        ("assets/app.plan", "unsupported Android library asset"),
        ("assets/../caps.json", "unsupported Android library asset"),
        ("assets/caps.json", "differs from an asset another library ships"),
    ] {
        aar(&root, "two", "example.two", file, "[]", "");
        let err = stage_android_native_views(&plan, &root, &out).unwrap_err();
        assert!(err.contains(expected), "{file}: {err}");
        assert!(!out.exists());
    }
}
