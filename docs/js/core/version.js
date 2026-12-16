// The website's version, sent to the relay in the Join trailer (spec §4.1.1). Must equal the Cargo
// workspace version: a Rust test (protocol crate, `web_version_matches_cargo`) fails when it does not.
// The site has no build step, so this constant is edited by hand when the version is bumped.
export const CLIENT_VERSION = "0.1.2";
export const CLIENT_PLATFORM = "web";
