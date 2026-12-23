//! Apollo Command Center user-session broker.
//! This service is deliberately unprivileged and does not collect user data.

#[cfg(target_os = "macos")]
#[path = "apollo-companiond/console.rs"]
mod console;
#[path = "apollo-companiond/machine.rs"]
mod machine;
#[path = "apollo-companiond/service.rs"]
mod service;
#[cfg(target_os = "macos")]
#[path = "apollo-companiond/signature.rs"]
mod signature;
#[path = "apollo-behavior-lab/store.rs"]
mod store;

fn main() -> std::io::Result<()> {
    service::run()
}
