<!-- Published on exact.expo.dev. Keep contributor notes, LLPs, and checklists in README.md or issues/. -->

# Build an app-owned module

Check the [standard packages](PACKAGES.md) and the [built-in
features](BUILTINS.md) first. Build an app-owned module for a platform
feature that they do not cover.

Start in an app directory with an `app.json` and an `app.contract`. Run
`exact module new meter`. This adds `local/meter` to `packages` and writes
a small provider for each of web, iOS, Android and macOS. Run the command
once. Edit the files it created directly.

```text
modules/meter/
  module.contract
  web/index.mjs
  ios/Meter.swift
  android/Meter.kt
  macos/Meter.swift
```

The generated declaration exports `async read() -> string`. The starter
returns `"ready"`. To see it on screen, use this component in a test app.

```text
use read from "local/meter"

component App:
  state status = "Waiting"
  mutation answer as shape string then display
  action start:
    send answer = read()
  action display:
    match answer:
      some(value):
        status = value
      none:
        status = "Read failed"
  view:
    column:
      button "Read" press=start
      text (failed(answer) ? "Read failed" : status)
```

From the app directory, run `exact check app.contract`, then
`exact module inspect ios`. Use `android`, `macos` or `web` to inspect
the corresponding target. Press Read to see the result. A missing implementation on a selected host
is a build error. Check `failed(answer)` to display a refused request.
The mutation's `then` action runs on a successful reply.

Use lowercase words separated by hyphens for the slug.
Keep the directory under the app root. Provider files must be regular files.

## Choose the public interface

Edit `module.contract`. Each package has one public surface. Scope it to
the permissions and dependencies you want to include together. For example,
a decoder that reads bytes and a scanner that uses a camera can share
a record type while shipping independently.

```text
type Reading = {
  value: string,
}

module:
  async describe(label: string) -> Reading
  value ready: boolean
  stream samples: string lossless(8)
  view meter-view:
    prop label: string
    event changed(value: string)
    command focus() once
```

A declaration describes all the members the provider must implement.
Keep helper functions private. Import a shared record with
`use Reading from "local/meter"` in another declaration. Both packages
must be listed. An import used only for its type brings in no provider.

- Use `async` for a single result. A Contract action can send the call
  to a mutation. For a snapshot read on screen entry, declare a published value.
- Use `present` in place of `async` for foreground UI. Initiate the call
  from a user action. Handle busy, denied and cancelled results.
- Read a published value or a stream as a Contract resource, for example
  `resource last = samples() when shown as shape string else empty()`.
  Closing the gate retires the request. Stop the producer on cancellation.
  An adapter for a push API must bound its own buffering and honor the
  declared delivery policy. Choose `latest-value`, `lossless(n)` or
  `loss-tolerant(n)`. Use a lossless source when every sample matters.
- A view has typed props, events with zero or one payload, and commands.
  Give each command target a stable, unique `id`. Call
  `meter-view.focus(target="first")` from an action after mounting
  `meter-view id="first" label="Meter" height=60`. The view owns cleanup.
  Commands targeting a hidden or retired instance can fail.

TypeScript can await an operation from an async function in `app.ts`.
To use the example declaration, import
`import { describe as describeMeter } from "local/meter"` and call
`await describeMeter({ label: "A" })`. Use `Uint8Array` for bytes.
Keep subscriptions, published values and view bindings in Contract.

## Implement the same member on each host

The [Shop example](../apps/shop/modules/) contains complete providers
for a reusable input and the operation that normalizes its text. The
[screen](../apps/shop/app.contract) imports them as follows.

```text
use normalize as normalizeItemCode from "local/item-code"
use item-entry from "local/item-entry"
```

When the input emits `entered`, the screen sends
`normalizeItemCode(value=value)` to its `itemCode` mutation. Only a
successful reply updates the query. The text field and service can be
replaced separately.

| Host | Provider entry | Libraries and resources |
|---|---|---|
| Web | Export operations from one `web/index.mjs`, `index.js` or `index.ts`. Each receives an options object and a context with an abort signal. Export `implementation(context)` for per-session state. | Use statically resolvable imports within the app. The publisher bundles lazy imports into the same content-addressed module. A second output such as an extracted CSS file requires separate packaging. |
| iOS and macOS | Put shared Swift in `apple/`, and platform-specific files in `ios/` or `macos/`. Give each selected file a distinct name. Import `ExactAppModules`, subclass `ExactModule` and implement the generated method signature. | Put a Swift package under `SDK/<Product>/Package.swift` in the platform directory. Use the product name for its directory. Keep the shared lock at `modules/Package.resolved`. Use `Resources/*.bundle` and `Frameworks/<sdk>/*.framework` for native inputs. |
| Android | Put Kotlin sources under `android/` in the generated package. Implement a suspending function with `ExactModuleContext` first, followed by the declared arguments in order. | Place JARs and AARs alongside the Kotlin provider. Give resource libraries distinct namespaces. A byte-identical shared archive is packaged once. |
| Linux | Put the provider in one `linux/lib.rs`. Any other file or directory in `linux/` is refused. Import the generated `super::api` module. For `async` operations, implement `Operations` on a `pub struct Provider` that implements `Default`. For `present` operations, implement `Presentations` on a `pub struct Presenter`. For a view, implement the view's `Implementation` on a `pub struct` named after the view in PascalCase, such as `ItemEntry`. Its `widget` method returns a `gtk::Widget`. | The provider builds against the `exact-linux` crate alone, and any other compiler input is refused. Keep it self-contained in `lib.rs`. Use GTK from `exact_linux::desktop::views::gtk`. Operation arguments and view props must be required `bool`, `number` or `string` values, and view events take no payload or one of those types. A result can also be `unit` or a record of such fields. A Linux module can require at most one capability: `clipboard.write` or `media.camera`. With a capability, it needs at least one operation, and every operation must be `present` and return `bool` (`media.camera` also allows `string` and needs a view). A view command must use `once` and take only required `bool`, `number` or `string` arguments, none named `target`. Streams and published values are refused. An app that uses Linux modules cannot also use an `app.ts` worker, a Rust query worker or custom protocol handlers. |

For a dynamic Apple framework, select the platform directory
`iphoneos`, `iphonesimulator` or `macosx` inside `Frameworks/`. Supply the
matching architecture, deployment target, bundle identifier, executable
and `FMWK` package type. Give the binary an install name such as
`@rpath/Reader.framework/Reader`. A versioned macOS framework can use
`@rpath/Reader.framework/Versions/A/Reader` with the normal relative
aliases. Include each non-system framework dependency separately on
the same platform. Keep nested executable code out of the bundle.
The simulator and macOS builders sign the embedded code before the app.
An iOS device build still needs provisioning and distribution signing.

The Android builder compiles library resources with `aapt2`. Check
resource names for conflicts across packages. A library's `assets/` files
join the APK uncompressed, listed with their SHA-256 in
`ExactLibraryAssets.json`. Two libraries may ship the same asset path only
with the same bytes, and a library asset cannot replace one the host
writes. A library's `proguard.txt` joins the R8 rules, so an `android/SDK/`
library can keep what its dependencies reach through reflection by
declaring `consumerProguardFiles`. The builder leaves a library's
`<application>` components, optional `uses-feature` entries, `<permission>`
declarations and placeholder permissions out of the app manifest and
prints each one. Its literal permissions still need approval in
`android.permissions`. A library that needs one of the components it
loses, ships native shared objects or needs a higher minimum SDK is
outside this build path.

To use a Gradle library, keep the Kotlin adapter alongside a standalone
`android/SDK/` project. Supply a Java library or an Android library with
a release variant, settings and build files, `gradle.lockfile` and
`gradle/verification-metadata.xml`. Enable
`dependencyLocking { lockAllConfigurations() }`. With the project's
Gradle and JDK installed, generate the lock and checksums from the SDK
directory. For a Java library use the following command.

```sh
gradle --write-locks --write-verification-metadata sha256 assemble dependencies --configuration runtimeClasspath
```

For an Android library use `assembleRelease` and `releaseRuntimeClasspath`.
Review and check in the pins. Exact invokes Gradle offline on a copy of
the selected inputs. Warm the cache or include a local Maven repository
in the SDK. Use the host Kotlin standard library. Resolve conflicting
versions of a shared dependency before building.

### Build for a phone

Start with the toolchain pinned by the app. Use Xcode on a Mac for iOS
modules or the Android SDK, NDK, Kotlin and JDK 17 for Android. The first
build fetches the matching platform part. Later builds reuse verified files.

```sh
exact build ios --profile app-drop
exact build android --profile app-drop
```

These commands prepare a device IPA and a test-signed APK. Upload the file
shown by the command to AppDrop when ready to share it. Omit `--release`
for an iOS preview. Use `--sdk simulator` with the direct profile to test
locally on an iOS simulator. Run `exact build macos` for a development
build. Add `--release` for a Mac release. Choose a toolchain that publishes
the matching host recipe.

The pinned release determines available native features. If the required
host is missing, select a release that includes it. A build plan inspects
the pin without downloading a host. A build checks the actual native links.

With a source toolchain, set `ANDROID_HOME` to the installed Android SDK
and select JDK 17. Run `exact build android --release --out dist`.
The builder compiles the native host and verifies `dist/app.apk`.
This APK uses a local test key. Use it on test devices. The Play profile
and unsigned output are unavailable through this command. Use `--plan`
to inspect the host selection without producing an APK.

For streams, return an async iterator on web or an `AsyncStream` on Apple.
The Kotlin function takes a final suspending `emit` callback and returns
its terminal value. Keep work scoped to the supplied context. Never route
a result to whichever screen happens to be current.

### Build a widget

Use [the input declaration](../apps/shop/modules/item-entry/module.contract)
and its five providers to see the same prop, `prompt`, and event, `entered`,
on each host. The binding names below follow the package `local/item-entry`
and exported view `item-entry`.

- On web, export a `roster` with an entry for each declared view. The view
  must be constructible with `new`. Use a class or ordinary function.
  It receives its mount element, initial props and event sink. A package with
  operations also exports `implementation(context)`. Resolve a presentation
  after the SDK has dismissed its UI, including on cancel.
- On iOS and macOS, import `ExactAppModules`. Register the generated view
  factory in `ItemEntryModule.views`. Subclass `LocalItemEntry_ItemEntry`,
  return the native control from `view`, update it in `update(_ props: Props)`
  and call `try emitEntered(value)` from its action. An operation returning
  `string` uses `async throws -> String`, as in [ItemCode](../apps/shop/modules/item-code/ios/ItemCode.swift).
- On Android, export `fun exactModule(context: ExactModuleContext): ExactModule`.
  Override `views` with a map from the tag to an `ExactNativeFactory`.
  The factory receives the module, props and events. Return an
  `ExactNativeInstance` whose `view` is the Android control.
- On Linux, implement `super::api::item_entry::Implementation` on
  `pub struct ItemEntry`. Build the GTK control in `new(events: Events)`,
  return it from `widget`, update it in `update(&mut self, props: Props)` and
  call `events.emit_entered(value)` from its signal handler.

For a command, implement `command(name, args)` on web,
`override fun command(name: String, arguments: Map<String, Any?>)` on
Android, `override func perform(_ command: Command) throws` on Apple and
`fn command(&mut self, command: Command)` on Linux. Switch on the
generated Swift cases or Rust `Command` variants. A
`command shutter(delay: boolean) once` declaration produces
`case .shutter(let delay)` in Swift and `Command::Shutter { delay }` in
Rust.

For a presented Swift operation, give the awaited result an explicit type.
A Boolean result uses `let accepted: Bool = try await self.context.present(context) { presenter, reply in … }`.
The callback receives an `ExactSDKReply<Bool>`. Call `reply.send(true)`
after dismissal, or `reply.send(false)` on cancel. Return a closure from the
presentation block to dismiss the UI if the request is revoked.

A web widget can mount a native input and remove it when its screen closes.

```js
class ItemEntry {
  constructor({ element, props, events }) {
    this.input = element.ownerDocument.createElement("input")
    this.input.onchange = () => events.emit("entered", this.input.value)
    this.setProps(props)
    element.append(this.input)
  }
  setProps({ prompt }) {
    this.input.setAttribute("aria-label", prompt)
  }
  destroy() {
    this.input.remove()
  }
}

export const roster = { "item-entry": { view: ItemEntry } }
```

`exact check` checks the declaration and its callers. Build each target to
compile its provider. Exercise the widget in the built app to check mounting,
event payloads, commands and cleanup. If a hostless walk reaches a call it cannot
answer, `exact verify` reports `verify.incomplete`. Test that call on its target.

For widgets, follow [the web roster](../apps/shop/modules/item-entry/web/index.mjs),
[the UIKit provider](../apps/shop/modules/item-entry/ios/ItemEntry.swift),
[the Kotlin factory](../apps/shop/modules/item-entry/android/ItemEntry.kt),
[the AppKit provider](../apps/shop/modules/item-entry/macos/ItemEntry.swift)
or [the GTK provider](../apps/shop/modules/item-entry/linux/lib.rs).
Explicit width and height work across hosts. On Android, a widget can
call `events.intrinsicSize(width, height)` with positive dimensions in dp
when its preferred size changes. The host ignores stale mount updates.
Test navigation away and back, two widgets
at once, focus, button overlays and denied permission on every target.

## Ask for access

Add a line such as `requires media.camera` inside the module section.
Authorize the same capability in the app's `grants`. A declaration and a
platform prompt serve different purposes. The person using the device
can still deny access.

For camera capture, supply a localized, nonblank purpose in
`apple.permissions.NSCameraUsageDescription`. On Android, declare
`android.permission.CAMERA` as a literal `uses-permission` in the package's
`android/AndroidManifest.xml` and approve it in `android.permissions`.
Ask for access from the foreground request. For example, call
`try await self.context.request(.camera, for: call)` in Swift or
`context.requestPermission("android.permission.CAMERA")` in Kotlin.

On Apple, `media.microphone` needs a nonblank purpose in
`apple.permissions.NSMicrophoneUsageDescription`, and `photos.library`
needs one in `apple.permissions.NSPhotoLibraryUsageDescription`.
Changing any of these purposes requires a new native release.

On Apple, use `self.context.present(call)` to receive the presenter and
a single-use reply. Use `withSDKResult` for a dedicated callback channel.
Return cleanup code that unregisters the callback or dismisses the view.
For browser authentication, declare `requires auth.redirect` and register
a dedicated callback scheme in `host.ios.urlSchemes` or
`host.macos.urlSchemes`. Use
`self.context.authenticate(call, start: url, callback: redirect)`.
The selected provider reserves those schemes for outstanding requests.
If a Mac app uses this grant and omits `host.macos.urlSchemes`, its
custom protocol handlers serve as callbacks for compatibility.

On Android, `context.present(intent)` returns an `ExactActivityResult`
with a result code and optional data. Use `context.onStop` to release
observers. For a widget with a separate drawing surface, declare
`separateSurface = true` on the factory. See the
[scanner trial](../android/hybrid/tests/fixtures/scanner/DEVICE.md)
for the tested placements and the retry behavior.

A web `present` operation receives the calling document and an abort signal
in its second argument. Use the document's window for UI. Each live root
owns its pending presentation. A second presentation while the first is
outstanding returns a busy error.

On Linux, a `present` operation in `Presentations` returns `Editor` for a
modal GTK dialog, `WriteText` for `clipboard.write` or `RequestCamera` for
`media.camera` (re-exported from `super::api`). After camera access is
granted, the module's view calls `events.camera(mode, receive)` to stream
frames or scan barcodes. A second presentation while one is pending returns
a busy error.

## Open a link in the app

Declare an app route in `app.json` for a custom link that can start the
app or open a screen in an existing session.

```json
{
  "protocol_handlers": [
    { "protocol": "orders-demo", "url": "/open?source=%s" }
  ]
}
```

Declare the `/open` route in Contract. Read the original link with
`searchParam(top(nav), "source")` when that route is active. A query
parameter preserves slashes, the inner query and the fragment. A path
parameter refuses decoded slashes. Treat the link as external input.
Validate its contents before starting a new operation.

Keep authentication callbacks on distinct schemes. A link cannot resume
an operation from a previous process. The receiving activity, scene or
window owns the navigation.

## Rebuild after a native edit

Use the same development build command and output directory. The builder
can reuse the host for a Swift or Kotlin edit or a change to the provider
list when the app still needs the same host features. A new service, SDK,
compiler or target can require a fresh build. The build still links and
packages the current app. Launch the new artifact to exercise the change.

This applies to eligible standalone Apple development builds and the
Android host classes. Apple release builds and some host combinations
retain the full build. See [LLP 1172.008.002](../llp/1172.008.002-reusing-the-native-host.rfc.md)
for the measured scope.

The [Stocktake example](../apps/stocktake/README.md) uses one shared Swift
provider per module and two Android modules with the same external library.
Change a file in `apple/` to rebuild both Apple targets. Put resources,
frameworks and package dependencies under the appropriate platform directory.

## Check an update

Listing a package makes it available. An import used at runtime selects
it. To include a package for a later update, list its full ID in
`app.json` under `link` as well. Every public member of a selected package
enters its target's linked surface. Every grant must already be approved.

On iOS, you can remove the last runtime import and keep the local packages
in your project. The development build can use the prebuilt template again
if nothing else requires a native link. Remove any unused `link` entries
and native settings. Keep only declared package directories and the optional
`Package.resolved` file in `modules/`.

For a native update, obtain `ExactModules.json` from the original signed
artifact. Keep that file as the release baseline. From the updated app
directory, run these commands, substituting the target of that artifact.

```sh
exact module inspect ios --receipt candidate.json
exact push --check --recovery ExactModules.json --candidate candidate.json
```

The first command creates a new file. The second checks compatibility
locally. It does not upload the app or authenticate the source of either
file. A different app, target, public contract, implementation or new
grant requires a new native release. So does adding a protocol handler
or changing its destination. An update can drop a package or
start using a public sibling that was already linked.

For web, publish the complete site together and keep earlier hashed assets
available to open pages. Roll back the whole publication together.
