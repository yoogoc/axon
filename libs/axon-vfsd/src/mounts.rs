//! Boot-time bindings for the statically linked filesystem backends.
use crate::{Error, FilesystemKind, Mount, Namespace};

include!(concat!(env!("OUT_DIR"), "/mounts.rs"));

pub const ROOT_DEVICE: &str = "dev.blk.0";
pub const TMP_DEVICE: &str = "tmpfs";

/// Only known bindings survive decoding. Never retain paths from the wire or
/// allow a tmpfs to shadow files on the trusted root outside /tmp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MountPlan {
    root: Mount,
    kind: FilesystemKind,
    tmp: Option<Mount>,
}

impl TryFrom<&MountConfig> for MountPlan {
    type Error = Error;

    fn try_from(config: &MountConfig) -> Result<Self, Error> {
        let mut root = None;
        let mut kind = FilesystemKind::Ext4;
        let mut tmp = None;
        for spec in &config.mounts {
            let (slot, path, filesystem) = match (
                spec.path.as_str(),
                spec.fs.as_str(),
                spec.dev.as_deref(),
                spec.read_only,
            ) {
                ("/", "ext4", Some(ROOT_DEVICE), true) => (&mut root, "/", ROOT_DEVICE),
                ("/", "fat16", Some(ROOT_DEVICE), true) => {
                    kind = FilesystemKind::Fat16;
                    (&mut root, "/", ROOT_DEVICE)
                }
                ("/tmp", "tmpfs", None, _) => (&mut tmp, "/tmp", TMP_DEVICE),
                _ => return Err(Error::InvalidPath),
            };
            if slot
                .replace(Mount {
                    path,
                    filesystem,
                    read_only: spec.read_only,
                })
                .is_some()
            {
                return Err(Error::AlreadyMounted);
            }
        }
        Ok(Self {
            root: root.ok_or(Error::NotFound)?,
            kind,
            tmp,
        })
    }
}

impl MountPlan {
    pub fn validate_device_kind(&self, kind: FilesystemKind) -> Result<(), Error> {
        if kind == self.kind {
            Ok(())
        } else {
            Err(Error::InvalidPath)
        }
    }

    /// Consume the private bootstrap namespace only once the disk is ready.
    pub fn switch(self, mut early: Namespace) -> Result<Namespace, Error> {
        early.replace_mount(self.root)?;
        if let Some(tmp) = self.tmp {
            early.mount(tmp)?;
        }
        Ok(early)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use axon_axi::Message;

    #[test]
    fn validates_the_boot_device_format_before_switching_namespace() {
        let plan = MountPlan::try_from(&MountConfig {
            mounts: vec![MountSpec {
                path: "/".into(),
                fs: "ext4".into(),
                dev: Some(ROOT_DEVICE.into()),
                read_only: true,
            }],
        })
        .unwrap();
        assert_eq!(plan.validate_device_kind(FilesystemKind::Ext4), Ok(()));
        assert_eq!(
            plan.validate_device_kind(FilesystemKind::Fat16),
            Err(Error::InvalidPath)
        );
    }

    #[test]
    fn checked_bindings_replace_the_bootstrap_root_and_only_export_declared_tmpfs() {
        let mut config = MountConfig {
            mounts: vec![MountSpec {
                path: "/".into(),
                fs: "ext4".into(),
                dev: Some(ROOT_DEVICE.into()),
                read_only: true,
            }],
        };
        for mode in [None, Some(false), Some(true)] {
            config.mounts.truncate(1);
            if let Some(read_only) = mode {
                config.mounts.push(MountSpec {
                    path: "/tmp".into(),
                    fs: "tmpfs".into(),
                    dev: None,
                    read_only,
                });
            }
            let wire = config.encode_with_handles(0).unwrap();
            let decoded = MountConfig::decode_with_handles(&wire, 0).unwrap();
            let ns = MountPlan::try_from(&decoded)
                .unwrap()
                .switch(Namespace::with_root(TMP_DEVICE, false))
                .unwrap();
            let root = ns.resolve("/etc/axon").unwrap();
            assert_eq!(
                root,
                Mount {
                    path: "/",
                    filesystem: ROOT_DEVICE,
                    read_only: true
                }
            );
            let tmp = ns.resolve("/tmp/file").unwrap();
            assert_eq!(ns.mounts().count(), 1 + usize::from(mode.is_some()));
            if let Some(read_only) = mode {
                assert_eq!(
                    tmp,
                    Mount {
                        path: "/tmp",
                        filesystem: TMP_DEVICE,
                        read_only
                    }
                );
            } else {
                assert_eq!(tmp, root);
            }
        }
    }
}
