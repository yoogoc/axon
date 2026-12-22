//! Local event routes are granted by the host, not chosen from event data.
use crate::{Ctx, Error, Event, Mode, Next};
use alloc::vec::Vec;
use axon_events::{DispatchError, Realm};

impl From<DispatchError> for Error {
    fn from(error: DispatchError) -> Self {
        match error {
            DispatchError::InvalidName => Self::InvalidKey,
            DispatchError::WrongMode | DispatchError::TypeMismatch => Self::ProtocolMismatch,
            DispatchError::InvalidCapacity => Self::InvalidConfig,
            DispatchError::Full | DispatchError::SpawnRejected | DispatchError::IdExhausted => {
                Self::AtCapacity
            }
        }
    }
}

impl Ctx {
    pub fn with_events(mut self, realm: Realm) -> Self {
        self.events = Some(realm);
        self
    }

    fn bus(&self) -> Result<&Realm, Error> {
        if self.is_disposed() {
            return Err(Error::Disposed);
        }
        self.events.as_ref().ok_or(Error::NotFound)
    }

    pub fn on<E: Event>(
        &self,
        mode: Mode,
        handler: impl AsyncFn(E) -> Option<E::Output> + 'static,
    ) -> Result<(), Error> {
        let subscription = self.bus()?.on::<E>(mode, handler)?;
        self.effect(move || drop(subscription))
    }

    pub fn on_waterfall<E: Event>(
        &self,
        handler: impl for<'a> AsyncFn(E, Next<'a, E>) -> E::Output + 'static,
    ) -> Result<(), Error> {
        let subscription = self.bus()?.on_waterfall::<E>(handler)?;
        self.effect(move || drop(subscription))
    }

    // A local-only context must never report success for a durable publication.
    fn local<E: Event>(&self) -> Result<&Realm, Error> {
        let bus = self.bus()?;
        if E::DURABLE {
            return Err(Error::Unsupported);
        }
        Ok(bus)
    }

    /// The publisher owns a single task for the entire notification snapshot.
    pub async fn emit<E: Event + Clone>(&self, event: E) -> Result<(), Error> {
        Ok(self
            .local::<E>()?
            .emit(event, |task| {
                self.spawn(task).map_err(|_| DispatchError::SpawnRejected)
            })
            .await?)
    }

    pub async fn serial<E: Event + Clone>(&self, event: E) -> Result<Vec<E::Output>, Error> {
        Ok(self.local::<E>()?.serial(event).await?)
    }

    pub async fn parallel<E: Event + Clone>(&self, event: E) -> Result<Vec<E::Output>, Error> {
        Ok(self.local::<E>()?.parallel(event).await?)
    }

    pub async fn bail<E: Event + Clone>(&self, event: E) -> Result<Option<E::Output>, Error> {
        Ok(self.local::<E>()?.bail(event).await?)
    }

    pub async fn waterfall<E: Event>(
        &self,
        event: E,
        terminal: impl AsyncFnOnce(E) -> E::Output,
    ) -> Result<E::Output, Error> {
        Ok(self.local::<E>()?.waterfall(event, terminal).await?)
    }
}
