extern crate alloc;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Boot,
    Minimal,
    Server,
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
