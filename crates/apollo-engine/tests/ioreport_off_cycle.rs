#[test]
fn wake_and_sensor_tick_never_call_ioreport_native_reader_inline() {
    let main = include_str!("../../../src/bin/apollo-optimizerd/main.rs");
    let sensors = include_str!("../../../src/bin/apollo-optimizerd/daemon_sensor_tick.rs");
    let init = include_str!("../../../src/bin/apollo-optimizerd/daemon_init.rs");
    assert!(
        !main.contains("ioreport.begin_sample()"),
        "wake must not issue synchronous IOKit calls"
    );
    assert!(
        !sensors.contains("ioreport.end_sample()"),
        "sensor tick must not wait for a native sample"
    );
    assert!(
        !init.contains("IOReportReader::new()"),
        "initialization belongs to the native worker too"
    );
}
