//! A shared, process-local service table for colocated plugins. Clients
//! resolve the current binding on each call; in-flight calls retain the old
//! binding. No callback runs with the table borrowed.
use crate::{Error, ServiceKey};
use alloc::{rc::Rc, vec::Vec};
use core::{any::TypeId, cell::RefCell};

type Dispatch = dyn Fn(&[u8]) -> Result<Vec<u8>, Error>;

struct Binding {
    key: ServiceKey<'static>,
    protocol: TypeId,
    dispatch: Rc<Dispatch>,
}

#[derive(Clone, Default)]
pub struct Registry(Rc<RefCell<Vec<Binding>>>);

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn bound(&self, key: ServiceKey<'static>) -> bool {
        self.0.borrow().iter().any(|entry| entry.key == key)
    }

    pub(super) fn lookup<P: ?Sized + 'static>(
        &self,
        key: ServiceKey<'static>,
    ) -> Result<Rc<Dispatch>, Error> {
        let entries = self.0.borrow();
        let entry = entries
            .iter()
            .find(|entry| entry.key == key)
            .ok_or(Error::NotFound)?;
        if entry.protocol != TypeId::of::<P>() {
            return Err(Error::ProtocolMismatch);
        }
        Ok(entry.dispatch.clone())
    }

    pub(super) fn bind<P: ?Sized + 'static>(
        &self,
        key: ServiceKey<'static>,
        dispatch: impl Fn(&[u8]) -> Result<Vec<u8>, Error> + 'static,
    ) -> Result<impl FnOnce() + 'static, Error> {
        if self.bound(key) {
            return Err(Error::AlreadyRegistered);
        }
        let dispatch: Rc<Dispatch> = Rc::new(dispatch);
        let mut entries = self.0.borrow_mut();
        if entries.len() == 256 {
            return Err(Error::AtCapacity);
        }
        entries.try_reserve(1).map_err(|_| Error::AtCapacity)?;
        entries.push(Binding {
            key,
            protocol: TypeId::of::<P>(),
            dispatch: dispatch.clone(),
        });
        let registry = self.clone();
        Ok(move || {
            let mut entries = registry.0.borrow_mut();
            if let Some(i) = entries
                .iter()
                .position(|e| Rc::ptr_eq(&e.dispatch, &dispatch))
            {
                let removed = entries.swap_remove(i);
                drop(entries);
                drop(removed);
            }
        })
    }
}
