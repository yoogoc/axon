//! Compiled match rules gate access to preprobed transports. Matching alone
//! never initializes a device, binds a Realm instance or grants a DMA page.
use crate::{Device, DeviceTree, Error};
use axon_virtio::{RegisterIo, Transport};

struct Driver {
    plugin: &'static str,
    compatible: &'static str,
    device_id: u32,
}

// The host compiler rejects overlapping (compatible, device_id) pairs.
static DRIVERS: &[Driver] = include!(concat!(env!("OUT_DIR"), "/drivers.rs"));

pub struct MatchedTransport<R> {
    driver: &'static Driver,
    transport: Transport<R>,
}

impl DeviceTree {
    /// Use only the identification cached by Transport::new. An unrecognized
    /// pair yields no selectable transport and no resource-bearing entry.
    pub fn preprobe<R: RegisterIo>(
        &mut self,
        device: Device<'_>,
        transport: Transport<R>,
    ) -> Result<Option<MatchedTransport<R>>, Error> {
        let id = transport.info().device_id;
        let Some(driver) = DRIVERS
            .iter()
            .find(|driver| driver.compatible == device.compatible && driver.device_id == id)
        else {
            return Ok(None);
        };
        self.enumerate(device)?;
        Ok(Some(MatchedTransport { driver, transport }))
    }
}

impl<R: RegisterIo> MatchedTransport<R> {
    pub fn plugin(&self) -> &'static str {
        self.driver.plugin
    }

    /// The linked driver requests its own device ID. Check the compiled
    /// selection and the actual probe before consuming a slot, in MMIO order
    /// (the boot disk and journal use distinct instances of the same driver).
    pub fn take(
        slots: &mut [Option<Self>],
        requested: u32,
    ) -> Result<(usize, Transport<R>), Error> {
        for (index, slot) in slots.iter_mut().enumerate() {
            let Some(probe) = slot else { continue };
            if probe.driver.device_id != probe.transport.info().device_id {
                return Err(Error::BindingMismatch);
            }
            if probe.driver.device_id == requested {
                return Ok((index, slot.take().unwrap().transport));
            }
        }
        Err(Error::NotFound)
    }
}
