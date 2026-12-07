# Android NSD backend

The Android backend implements `MdnsService`, `MdnsBrowser`, `EventLoop` and
`TxtRecord` using Android's `NsdManager`. It requires API 21 or newer, JNI and
the Java bridge in this directory. No Avahi or Bonjour installation is needed.

## Application integration

1. Include `android/src` from this crate in the application's Java source set
   (copy it into your app or add its directory to Gradle `sourceSets.main.java`).
2. Declare `android.permission.INTERNET` in the app manifest.
3. Load your application's Rust `cdylib`, then call
   `org.zeroconf.android.NsdBridge.initialize(applicationContext)` from Java.
4. Export the initialization JNI symbol from that Rust library:

```rust,ignore
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_zeroconf_android_NsdBridge_initialize(
    env: zeroconf::android::jni::JNIEnv<'_>,
    class: zeroconf::android::jni::objects::JClass<'_>,
    context: zeroconf::android::jni::objects::JObject<'_>,
) {
    zeroconf::android::initialize_from_java(env, class, context);
}
```

5. Include `consumer-rules.pro` in your app's R8/ProGuard rules. JNI looks up
   the bridge class and methods by name.

The application context and bridge class are retained, not an Activity. Initialize
from a Java-originated JNI call so native worker threads use the app's class
loader. Calling registration/discovery before initialization returns an error.

## Use and lifecycle

Use the existing `zeroconf::prelude::*` traits and platform aliases. Poll the
returned event loop on a worker thread; callbacks are dispatched on the thread
calling `poll`, rather than Android listener threads. Polling may block for the
requested timeout. Dropping the event loop stops discovery or registration and
suppresses outstanding resolver results. The host app owns background execution
policy and any foreground service needed for continued operation.

The Java event queue is bounded. Overflow produces an error asking the consumer
to restart discovery. Legacy NSD resolution is serialized because concurrent
resolves are unreliable on older Android releases.

## Supported scope

- Default network/interface, local domain and automatically assigned host.
- Registration, resolution, service add/remove callbacks, and string TXT records.
- Explicit interfaces, custom hosts/domains and subtypes return errors.
- An in-flight legacy resolution cannot be cancelled; results after drop are ignored.
- The string TXT API does not preserve arbitrary binary TXT values.

## Validation

```sh
rustup target add aarch64-linux-android
cargo check -p zeroconf --tests --target aarch64-linux-android
cargo clippy -p zeroconf --lib --target aarch64-linux-android -- -D warnings
cargo check -p zeroconf --features serde --target aarch64-linux-android
javac -source 8 -target 8 -classpath "$ANDROID_HOME/platforms/android-35/android.jar" \
  -d /tmp/zeroconf-java android/src/org/zeroconf/android/NsdBridge.java
```

Run the Java command from the `zeroconf` package directory. Cross-compilation
checks do not exercise Android NSD. The original patch was tested on a physical
Android phone: backend validation and shared TXT tests passed, and desktop/phone
discovery succeeded in both directions in the Visible Dave application. Those
results describe the original application integration, not emulator coverage in CI.
