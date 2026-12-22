extern crate alloc;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Boot,
    Minimal,
    Server,
}
impl Profile {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Boot => "boot",
            Self::Minimal => "minimal",
            Self::Server => "server",
        }
    }

    pub fn manifest(self) -> Vec<u8> {
        let mut bytes = alloc::format!("profile={}\nbundles=", self.name()).into_bytes();
        for (i, bundle) in crate::bundles_for(self).iter().enumerate() {
            if i != 0 {
                bytes.push(b',');
            }
            bytes.extend_from_slice(bundle.name.as_bytes());
        }
        bytes.push(b'\n');
        bytes
    }

    /// Accept only the exact bundle order and framing emitted by the image builder.
    pub fn from_manifest(bytes: &[u8]) -> Option<Self> {
        let (first, _) = core::str::from_utf8(bytes).ok()?.split_once('\n')?;
        let profile = crate::parse_profile(first.strip_prefix("profile=")?).ok()?;
        (profile.manifest() == bytes).then_some(profile)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub name: &'static str,
    pub enabled: bool,
}
pub struct ProfileSet {
    profile: Profile,
    bundles: Vec<Bundle>,
}
impl ProfileSet {
    pub const fn new(profile: Profile) -> Self {
        Self {
            profile,
            bundles: Vec::new(),
        }
    }
    pub fn add_bundle(&mut self, bundle: Bundle) {
        self.bundles.push(bundle);
    }
    pub fn profile(&self) -> Profile {
        self.profile
    }
    pub fn enabled(&self) -> impl Iterator<Item = Bundle> + '_ {
        self.bundles.iter().copied().filter(|bundle| bundle.enabled)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_enabled_profile_bundles() {
        let mut set = ProfileSet::new(Profile::Server);
        set.add_bundle(Bundle {
            name: "base",
            enabled: true,
        });
        set.add_bundle(Bundle {
            name: "storage",
            enabled: false,
        });
        assert_eq!(set.profile(), Profile::Server);
        assert_eq!(set.enabled().count(), 1);
    }
}
