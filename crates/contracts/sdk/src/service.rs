//! Typed services. A `ServiceKey<T>` names a service and fixes its type; a
//! `Service` can only be built from a key and a value of that key's type, so a
//! provider and a consumer can never disagree on what lives under a name.

use std::any::Any;
use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::Arc;

/// The name of a service together with the type stored under it.
pub struct ServiceKey<T: ?Sized> {
    name: Cow<'static, str>,
    marker: PhantomData<fn() -> Arc<T>>,
}

impl<T: ?Sized> ServiceKey<T> {
    pub const fn new(name: &'static str) -> Self {
        Self { name: Cow::Borrowed(name), marker: PhantomData }
    }

    /// A key whose name is only known at run time (e.g. an executor chosen in config).
    pub fn named(name: impl Into<String>) -> Self {
        Self { name: Cow::Owned(name.into()), marker: PhantomData }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl<T: ?Sized> Clone for ServiceKey<T> {
    fn clone(&self) -> Self {
        Self { name: self.name.clone(), marker: PhantomData }
    }
}

impl<T: ?Sized> std::fmt::Debug for ServiceKey<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ServiceKey").field(&self.name).finish()
    }
}

/// A service value tagged with its key's name. Built only by `Service::new`,
/// so the stored type always matches the key it was registered under.
#[derive(Clone)]
pub struct Service {
    name: String,
    value: Arc<dyn Any + Send + Sync>,
}

impl Service {
    pub fn new<T: ?Sized + Send + Sync + 'static>(key: &ServiceKey<T>, value: Arc<T>) -> Self {
        Self { name: key.name().to_string(), value: Arc::new(value) }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The value, if `key` is the key it was built with.
    pub fn get<T: ?Sized + 'static>(&self, key: &ServiceKey<T>) -> Option<Arc<T>> {
        if key.name() != self.name {
            return None;
        }
        self.value.downcast_ref::<Arc<T>>().cloned()
    }
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Service").field(&self.name).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    trait Greeter: Send + Sync {
        fn hi(&self) -> &'static str;
    }
    struct En;
    impl Greeter for En {
        fn hi(&self) -> &'static str { "hi" }
    }

    const GREETER: ServiceKey<dyn Greeter> = ServiceKey::new("greeter");

    #[test]
    fn a_service_comes_back_only_through_its_own_key() {
        let s = Service::new(&GREETER, Arc::new(En) as Arc<dyn Greeter>);
        assert_eq!(s.get(&GREETER).map(|g| g.hi()), Some("hi"));
        let same_name_other_type: ServiceKey<String> = ServiceKey::new("greeter");
        assert!(s.get(&same_name_other_type).is_none());
        assert!(s.get(&ServiceKey::<dyn Greeter>::named("other")).is_none());
    }
}
