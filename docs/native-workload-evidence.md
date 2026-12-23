# Native workload measurements

The workload classifier consumes a bounded sample of top processes. Its CPU
feature is the mean of observed CPU/wall ratios (each capped at one), not host
utilization. Only two reads of the same process birth contribute a ratio.
After wake the first read establishes a baseline, not a zero. The RSS feature
is the sum for the sampled processes divided by actual physical memory; it is
not unique resident memory, memory pressure, or an estimate of swap latency.

GPU active residency is a measured fraction, with expiry determined by the
source. A watt is not a utilization unit. Absent GPU, CPU or RAM features are
omitted from centroid distance and reduce confidence. The confidence is a
heuristic, not a calibrated probability. ANE power in the hardware snapshot
is a separate observation; it does not identify an app or prove model placement.

## Check a Mac without root

From the repository in Bash, with no other Cargo build active:

```bash
source scripts/hardware-build-profile.sh
cargo test --locked -p apollo-engine --lib self_rusage_duration_agrees_with_process_cpu_clock
```

The test brackets two self-process rusage reads with the independent POSIX
process CPU clock. Time fields are converted with the host's Mach timebase;
the process birth token remains opaque. On the development M4, a separate
sample gave 3,600,562 raw CPU ticks, or 150,023,416 ns at 125/3, against
150,031,000 ns on the process clock. This verifies units on that machine,
not improvement in application latency or transfer accuracy on other chips.
