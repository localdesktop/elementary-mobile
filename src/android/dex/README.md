This directory stores JVM bytecode artifacts that the on-device `cargo run` APK builder can embed without requiring a Java or Kotlin toolchain in Termux.

`classes.dex` currently contains the Java classes in [`../java/app/polarbear/`](../java/app/polarbear/): the keyboard accessibility service, the prompt that asks before turning it on, the external display presentation with its trackpad controls, the phone keyboard helper, the App info settings activity, the clipboard content provider, and the UI-thread setup WebView helper.

To regenerate it on a machine with `javac`, `d8`, and Android platform `android.jar` available:

```bash
mkdir -p /tmp/localdesktop-a11y/classes /tmp/localdesktop-a11y/dex
javac \
  -source 8 \
  -target 8 \
  -bootclasspath "$ANDROID_SDK_ROOT/platforms/android-33/android.jar" \
  -d /tmp/localdesktop-a11y/classes \
  src/android/java/app/polarbear/*.java
"$ANDROID_SDK_ROOT/build-tools/35.0.0/d8" \
  --lib "$ANDROID_SDK_ROOT/platforms/android-33/android.jar" \
  --min-api 21 \
  --output /tmp/localdesktop-a11y/dex \
  /tmp/localdesktop-a11y/classes/app/polarbear/*.class
cp /tmp/localdesktop-a11y/dex/classes.dex src/android/dex/classes.dex
```
