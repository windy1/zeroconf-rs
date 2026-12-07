//! Android NSD backend. Package `android/src` in the host APK and call
//! `NsdBridge.initialize(applicationContext)` after loading the native library.
//! Callbacks are dispatched by `poll`, never from Android's listener threads.
use crate::{prelude::*, *};
pub use jni;
use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JClass, JObject, JString, JValue},
};
use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

struct Runtime {
    vm: JavaVM,
    context: GlobalRef,
    class: GlobalRef,
}
static RUNTIME: OnceLock<Runtime> = OnceLock::new();
fn err(e: impl std::fmt::Display) -> error::Error {
    format!("Android NSD: {e}").into()
}
fn runtime() -> Result<&'static Runtime> {
    RUNTIME
        .get()
        .ok_or_else(|| err("call NsdBridge.initialize first"))
}

/// Initialize once from a Java-originated JNI call so its class loader is retained.
pub fn initialize(env: &mut JNIEnv<'_>, class: JClass<'_>, context: JObject<'_>) -> Result<()> {
    if RUNTIME.get().is_some() {
        return Ok(());
    }
    let app = env
        .call_method(
            context,
            "getApplicationContext",
            "()Landroid/content/Context;",
            &[],
        )
        .and_then(|v| v.l())
        .map_err(err)?;
    let rt = Runtime {
        vm: env.get_java_vm().map_err(err)?,
        context: env.new_global_ref(app).map_err(err)?,
        class: env.new_global_ref(class).map_err(err)?,
    };
    let _ = RUNTIME.set(rt);
    Ok(())
}

pub fn initialize_from_java(mut env: JNIEnv<'_>, class: JClass<'_>, context: JObject<'_>) {
    if let Err(e) = initialize(&mut env, class, context) {
        let _ = env.throw_new("java/lang/IllegalStateException", e.to_string());
    }
}

/// Android stores TXT data without native Avahi/Bonjour allocation.
#[derive(Clone, PartialEq)]
pub struct AndroidTxtRecord(HashMap<String, String>);
impl TTxtRecord for AndroidTxtRecord {
    fn new() -> Self {
        Self(HashMap::new())
    }
    fn insert(&mut self, k: &str, v: &str) -> Result<()> {
        if k.is_empty()
            || !k.bytes().all(|b| (0x20..=0x7e).contains(&b) && b != b'=')
            || k.len() + 1 + v.len() > 255
        {
            return Err(err("invalid TXT key or entry exceeds 255 bytes"));
        }
        let size: usize = self
            .0
            .iter()
            .filter(|(key, _)| *key != k)
            .map(|(k, v)| k.len() + v.len() + 2)
            .sum();
        if size + k.len() + v.len() + 2 > 65535 {
            return Err(err("TXT record exceeds 65535 bytes"));
        }
        self.0.insert(k.into(), v.into());
        Ok(())
    }
    fn get(&self, k: &str) -> Option<String> {
        self.0.get(k).cloned()
    }
    fn remove(&mut self, k: &str) -> Option<String> {
        self.0.remove(k)
    }
    fn contains_key(&self, k: &str) -> bool {
        self.0.contains_key(k)
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn iter<'a>(&'a self) -> Box<dyn Iterator<Item = (String, String)> + 'a> {
        Box::new(self.0.iter().map(|(k, v)| (k.clone(), v.clone())))
    }
    fn keys<'a>(&'a self) -> Box<dyn Iterator<Item = String> + 'a> {
        Box::new(self.0.keys().cloned())
    }
    fn values<'a>(&'a self) -> Box<dyn Iterator<Item = String> + 'a> {
        Box::new(self.0.values().cloned())
    }
}
type Context = Arc<dyn Any + Send + Sync>;
enum Callback {
    Browser(Option<Arc<ServiceBrowserCallback>>),
    Service(Option<Arc<ServiceRegisteredCallback>>),
}

/// Owns an NSD operation; dropping this handle stops it and releases its listeners.
pub struct AndroidEventLoop {
    bridge: GlobalRef,
    callback: Callback,
    context: Option<Context>,
    kind: ServiceType,
    poll_lock: Mutex<()>,
}
impl AndroidEventLoop {
    fn start(
        kind: &ServiceType,
        name: Option<&str>,
        port: u16,
        txt: Option<&AndroidTxtRecord>,
        callback: Callback,
        context: Option<Context>,
    ) -> Result<Self> {
        if !kind.sub_types().is_empty() {
            return Err(err(
                "Android subtype registration/browsing is not supported yet",
            ));
        }
        let rt = runtime()?;
        let mut env = rt.vm.attach_current_thread().map_err(err)?;
        let spec=serde_json::json!({"kind":format!("_{}._{}.",kind.name(),kind.protocol()),"name":name,"port":port,"txt":txt.map(|t| &t.0)}).to_string();
        let spec = env.auto_local(JObject::from(env.new_string(spec).map_err(err)?));
        let result = env.call_static_method(
            <&JClass>::from(rt.class.as_obj()),
            "start",
            "(Landroid/content/Context;Ljava/lang/String;)Lorg/zeroconf/android/NsdBridge;",
            &[JValue::Object(rt.context.as_obj()), JValue::Object(&spec)],
        );
        let obj = match result {
            Ok(v) => v.l().map_err(err)?,
            Err(e) => {
                let _ = env.exception_clear();
                return Err(err(e));
            }
        };
        Ok(Self {
            bridge: {
                let obj = env.auto_local(obj);
                env.new_global_ref(&obj).map_err(err)?
            },
            callback,
            context,
            kind: kind.clone(),
            poll_lock: Mutex::new(()),
        })
    }
    fn dispatch(&self, v: serde_json::Value) -> Result<()> {
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        let failure = v["error"].as_str().map(err);
        match &self.callback {
            Callback::Service(Some(cb)) => cb(
                match failure {
                    Some(e) => Err(e),
                    None => ServiceRegistration::builder()
                        .name(text("name"))
                        .service_type(self.kind.clone())
                        .domain("local".into())
                        .build()
                        .map_err(err),
                },
                self.context.clone(),
            ),
            Callback::Browser(Some(cb)) => {
                let event = if let Some(e) = failure {
                    Err(e)
                } else if text("event") == "remove" {
                    Ok(BrowserEvent::Remove(
                        ServiceRemoval::builder()
                            .name(text("name"))
                            .kind(format!("_{}._{}", self.kind.name(), self.kind.protocol()))
                            .domain("local".into())
                            .build()
                            .map_err(err)?,
                    ))
                } else {
                    let mut txt = AndroidTxtRecord::new();
                    if let Some(entries) = v["txt"].as_object() {
                        for (k, val) in entries {
                            txt.insert(k, val.as_str().unwrap_or_default())?;
                        }
                    }
                    Ok(BrowserEvent::Add(
                        ServiceDiscovery::builder()
                            .name(text("name"))
                            .service_type(self.kind.clone())
                            .domain("local".into())
                            .host_name(text("host"))
                            .address(text("address"))
                            .port(v["port"].as_u64().unwrap_or_default() as u16)
                            .txt(Some(txt))
                            .build()
                            .map_err(err)?,
                    ))
                };
                cb(event, self.context.clone());
            }
            _ => {}
        }
        Ok(())
    }
}
impl TEventLoop for AndroidEventLoop {
    fn poll(&self, timeout: Duration) -> Result<()> {
        // Concurrent polling could reorder callbacks; reject it rather than deadlock on reentry.
        let _guard = self
            .poll_lock
            .try_lock()
            .map_err(|_| err("event loop is already being polled"))?;
        let rt = runtime()?;
        let mut env = rt.vm.attach_current_thread().map_err(err)?;
        let payload = env
            .with_local_frame(
                16,
                |env| -> std::result::Result<Option<String>, jni::errors::Error> {
                    let s = env
                        .call_method(
                            self.bridge.as_obj(),
                            "poll",
                            "(J)Ljava/lang/String;",
                            &[JValue::Long(
                                timeout.as_millis().min(i64::MAX as u128) as i64
                            )],
                        )?
                        .l()?;
                    if s.is_null() {
                        return Ok(None);
                    }
                    let s = JString::from(s);
                    let text: String = env.get_string(&s)?.into();
                    Ok(Some(text))
                },
            )
            .map_err(|e| {
                let _ = env.exception_clear();
                err(e)
            })?;
        if let Some(text) = payload {
            self.dispatch(serde_json::from_str(&text).map_err(err)?)?;
        }
        Ok(())
    }
}
impl Drop for AndroidEventLoop {
    fn drop(&mut self) {
        let Ok(rt) = runtime() else {
            return;
        };
        let Ok(mut env) = rt.vm.attach_current_thread() else {
            return;
        };
        if env
            .call_method(self.bridge.as_obj(), "close", "()V", &[])
            .is_err()
        {
            let _ = env.exception_clear();
        }
    }
}

/// Android implementation of the common browser interface.
pub struct AndroidBrowser {
    kind: ServiceType,
    interface: NetworkInterface,
    callback: Option<Arc<ServiceBrowserCallback>>,
    context: Option<Context>,
}
impl TMdnsBrowser for AndroidBrowser {
    fn new(kind: ServiceType) -> Self {
        Self {
            kind,
            interface: NetworkInterface::Unspec,
            callback: None,
            context: None,
        }
    }
    fn set_network_interface(&mut self, v: NetworkInterface) {
        self.interface = v;
    }
    fn network_interface(&self) -> NetworkInterface {
        self.interface
    }
    fn set_service_callback(&mut self, v: Box<ServiceBrowserCallback>) {
        self.callback = Some(v.into());
    }
    fn set_context(&mut self, v: Box<dyn Any + Send + Sync>) {
        self.context = Some(v.into());
    }
    fn context(&self) -> Option<&(dyn Any + Send + Sync)> {
        self.context.as_deref()
    }
    fn browse_services(&mut self) -> Result<EventLoop> {
        if self.interface != NetworkInterface::Unspec {
            return Err(err("Android interface selection is not supported yet"));
        }
        AndroidEventLoop::start(
            &self.kind,
            None,
            0,
            None,
            Callback::Browser(self.callback.clone()),
            self.context.clone(),
        )
    }
}
/// Android implementation of the common registration interface.
pub struct AndroidService {
    kind: ServiceType,
    port: u16,
    name: Option<String>,
    interface: NetworkInterface,
    domain: Option<String>,
    host: Option<String>,
    txt: Option<AndroidTxtRecord>,
    callback: Option<Arc<ServiceRegisteredCallback>>,
    context: Option<Context>,
}
impl TMdnsService for AndroidService {
    fn new(kind: ServiceType, port: u16) -> Self {
        Self {
            kind,
            port,
            name: None,
            interface: NetworkInterface::Unspec,
            domain: None,
            host: None,
            txt: None,
            callback: None,
            context: None,
        }
    }
    fn set_name(&mut self, v: &str) {
        self.name = Some(v.into());
    }
    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    fn set_network_interface(&mut self, v: NetworkInterface) {
        self.interface = v;
    }
    fn network_interface(&self) -> NetworkInterface {
        self.interface
    }
    fn set_domain(&mut self, v: &str) {
        self.domain = Some(v.into());
    }
    fn domain(&self) -> Option<&str> {
        self.domain.as_deref()
    }
    fn set_host(&mut self, v: &str) {
        self.host = Some(v.into());
    }
    fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }
    fn set_txt_record(&mut self, v: TxtRecord) {
        self.txt = Some(v);
    }
    fn txt_record(&self) -> Option<&TxtRecord> {
        self.txt.as_ref()
    }
    fn set_registered_callback(&mut self, v: Box<ServiceRegisteredCallback>) {
        self.callback = Some(v.into());
    }
    fn set_context(&mut self, v: Box<dyn Any + Send + Sync>) {
        self.context = Some(v.into());
    }
    fn context(&self) -> Option<&(dyn Any + Send + Sync)> {
        self.context.as_deref()
    }
    fn register(&mut self) -> Result<EventLoop> {
        if self.interface != NetworkInterface::Unspec
            || self.host.is_some()
            || self
                .domain
                .as_deref()
                .is_some_and(|d| d != "local" && d != "local.")
        {
            return Err(err(
                "Android supports the default network, local domain and automatic host only",
            ));
        }
        AndroidEventLoop::start(
            &self.kind,
            Some(self.name.as_deref().unwrap_or("Rust service")),
            self.port,
            self.txt.as_ref(),
            Callback::Service(self.callback.clone()),
            self.context.clone(),
        )
    }
}

#[cfg(test)]
mod android_tests {
    use super::*;
    #[test]
    fn txt_rejects_invalid_entries_without_changing_existing_value() {
        let mut txt = AndroidTxtRecord::new();
        txt.insert("protocol", "emidi-sync-v1").unwrap();
        assert!(txt.insert("bad=key", "x").is_err());
        assert!(txt.insert("", "x").is_err());
        assert!(txt.insert("protocol", &"x".repeat(256)).is_err());
        assert_eq!(txt.get("protocol").as_deref(), Some("emidi-sync-v1"));
        assert_eq!(txt.len(), 1);
    }
    #[test]
    fn unsupported_interface_is_an_explicit_error() {
        let mut browser = AndroidBrowser::new(ServiceType::new("e-midi", "tcp").unwrap());
        browser.set_network_interface(NetworkInterface::AtIndex(1));
        assert!(
            browser
                .browse_services()
                .err()
                .unwrap()
                .to_string()
                .contains("interface")
        );
        let mut service = AndroidService::new(ServiceType::new("e-midi", "tcp").unwrap(), 7447);
        service.set_host("example.test");
        assert!(
            service
                .register()
                .err()
                .unwrap()
                .to_string()
                .contains("automatic host")
        );
    }
    #[test]
    fn missing_initialization_returns_error() {
        if RUNTIME.get().is_none() {
            let mut browser = AndroidBrowser::new(ServiceType::new("e-midi", "tcp").unwrap());
            assert!(
                browser
                    .browse_services()
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("initialize")
            );
        }
    }
}
