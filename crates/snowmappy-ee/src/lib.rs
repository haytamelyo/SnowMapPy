//! SnowMapPy's Earth Engine client: Google sign-in (`auth`), the REST calls
//! (`rest`), the region file (`shp`) and the source that feeds the core from Earth Engine
//! (`source`). It never reads a credential file: tokens come from the person's own sign-in,
//! kept in the system's credential store, or from the program that lends its own.
pub mod auth;
pub mod npy;
pub mod proj;
pub mod rest;
pub mod shp;
pub mod source;
pub mod tiff;
mod web;

use snowmappy_core::Res;

/// A client for the signed-in account and its chosen project.
pub fn connect() -> Res<rest::Client> {
    let (project, tokens) = auth::account()?;
    rest::Client::new(&project, tokens)
}

/// Choose the Cloud project, once Earth Engine has answered under it: one that is not registered,
/// or not the person's, is refused at once with what to do. Without a connection it is kept as it is.
pub fn choose_project(project: &str) -> Res<()> {
    auth::valid_project(project)?;
    match source::latest_day(&rest::Client::new(project, Box::new(auth::Account::default()))?) {
        Err(e) if !rest::passing(&e.to_string()) => Err(e),
        _ => auth::set_project(project),
    }
}
