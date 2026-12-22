use alloc::vec;
use alloc::vec::Vec;
use crate::profile::{Bundle, Profile};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error { UnknownProfile }
pub fn bundles_for(profile: Profile) -> Vec<Bundle> { match profile { Profile::Boot => vec![Bundle{name:"base",enabled:true}], Profile::Minimal => vec![Bundle{name:"base",enabled:true},Bundle{name:"storage",enabled:true}], Profile::Server => vec![Bundle{name:"base",enabled:true},Bundle{name:"storage",enabled:true},Bundle{name:"net",enabled:true}] } }
pub fn parse_profile(name: &str) -> Result<Profile, Error> { match name { "boot" => Ok(Profile::Boot), "minimal" => Ok(Profile::Minimal), "server" => Ok(Profile::Server), _ => Err(Error::UnknownProfile) } }
#[cfg(test)]
mod tests { use super::*; #[test] fn maps_profile_names_to_bundles() { assert_eq!(bundles_for(parse_profile("server").unwrap()).len(),3); assert_eq!(parse_profile("unknown"),Err(Error::UnknownProfile)); } }
