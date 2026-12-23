//! Read-only probe in the caller's session; does not contact or reconfigure Apollo.
use apollo_engine::engine::foreground::ForegroundDetector;

fn main() {
    let state = ForegroundDetector::new().detect();
    println!("{}", serde_json::to_string_pretty(&state).unwrap());
    if !state.is_available() {
        std::process::exit(2);
    }
}
