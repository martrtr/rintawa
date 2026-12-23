//! JNI entry point for commands from the private Android service.

use crate::{Service, diagnostics};
use anyhow::Result;
use jni::{
    JNIEnv,
    objects::{JObject, JString},
    sys::jstring,
};
use serde_json::{Value, json};
use std::{cell::RefCell, panic::AssertUnwindSafe, path::Path};

thread_local! {
    static SERVICE: RefCell<Service> = RefCell::new(Service::default());
}

fn dispatch(env: &mut JNIEnv<'_>, root: JString<'_>, request: JString<'_>) -> Result<Value> {
    let root: String = env.get_string(&root)?.into();
    let input: String = env.get_string(&request)?.into();
    let command = serde_json::from_str(&input)?;
    SERVICE.with_borrow_mut(|service| service.handle(Path::new(&root), command))
}

// SAFETY: the only export of the library has the exact JVM name and signature
// declared by org.rintawa.app.Native. No JNI references survive this call.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_rintawa_app_Native_call(
    mut env: JNIEnv,
    _object: JObject,
    root: JString,
    request: JString,
) -> jstring {
    diagnostics::init();
    let mut output =
        match std::panic::catch_unwind(AssertUnwindSafe(|| dispatch(&mut env, root, request))) {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => json!({"error":format!("{error:#}")}),
            Err(_) => json!({"error":"Host panic. Restart the service.", "fatal":true}),
        };
    let lines = diagnostics::drain();
    if !lines.is_empty() {
        output["log"] = json!(lines);
    }
    env.new_string(output.to_string())
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}
