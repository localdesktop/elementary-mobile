use jni::{
    objects::{JClass, JObject},
    sys::jobject,
    JNIEnv,
};
use winit::platform::android::activity::AndroidApp;

fn load_setup_webview<'local>(
    env: &mut JNIEnv<'local>,
    activity: &JObject,
) -> jni::errors::Result<JClass<'local>> {
    let loader = env
        .call_method(
            activity,
            "getClassLoader",
            "()Ljava/lang/ClassLoader;",
            &[],
        )?
        .l()?;
    let name = env.new_string("app.polarbear.SetupWebView")?;
    let class = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[(&name).into()],
        )?
        .l()?;
    Ok(JClass::from(class))
}

/// Shows the setup progress or unsupported-device WebView popup on the activity's main UI thread.
pub fn show_webview_popup(env: &mut JNIEnv, android_app: &AndroidApp, url: &str) {
    let activity = unsafe { JObject::from_raw(android_app.activity_as_ptr() as jobject) };
    let result = (|| -> jni::errors::Result<()> {
        let class = load_setup_webview(env, &activity)?;
        let url = env.new_string(url)?;
        env.call_static_method(
            class,
            "show",
            "(Landroid/app/Activity;Ljava/lang/String;)V",
            &[(&activity).into(), (&url).into()],
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        log::error!("Failed to show WebView popup: {error}");
        let _ = env.exception_clear();
    }
}

/// Dismisses any setup WebView popup on the activity's main UI thread.
pub fn close_webview_popups(env: &mut JNIEnv, android_app: &AndroidApp) {
    let activity = unsafe { JObject::from_raw(android_app.activity_as_ptr() as jobject) };
    let result = (|| -> jni::errors::Result<()> {
        let class = load_setup_webview(env, &activity)?;
        env.call_static_method(
            class,
            "dismiss",
            "(Landroid/app/Activity;)V",
            &[(&activity).into()],
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        log::error!("Failed to close WebView popup: {error}");
        let _ = env.exception_clear();
    }
}
