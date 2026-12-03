// CardDAV HTTP handlers live in the api crate so they can share application state and sqlx pools.
pub mod auth;
pub mod ctag;
pub mod handlers;
pub mod href;
pub mod methods;
pub mod xml;
