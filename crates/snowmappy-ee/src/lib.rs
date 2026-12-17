//! SnowMapPy's Earth Engine client: Google sign-in (`auth`), the REST calls
//! (`rest`), the region file (`shp`) and the source that feeds the core from Earth Engine
//! (`source`). It never reads a credential file: tokens come from the person's own sign-in,
//! kept in the system's credential store.
pub mod auth;
pub mod npy;
pub mod proj;
pub mod rest;
pub mod shp;
pub mod source;
pub mod tiff;

use snowmappy_core::Res;

/// A client for the signed-in account and its chosen project.
pub fn connect() -> Res<rest::Client> {
    auth::client()?; // a build without the sign-in says so before anything else
    rest::Client::new(&auth::project()?, Box::new(auth::Account::default()))
}
