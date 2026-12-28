use std::collections::HashMap;
use std::process;

use chrono::NaiveDateTime;
use clap::Parser;
use futures::future::join_all;
use tokio::process::Command;
use tokio::signal;
use tokio::time::{Duration, timeout};
use tracing::{debug, error, info};

use anyhow::Result;
#[cfg(feature = "otel")]
use opentelemetry::trace::TracerProvider as _;
#[cfg(feature = "otel")]
use opentelemetry_otlp::WithExportConfig;
#[cfg(feature = "otel")]
use opentelemetry_sdk as otel_sdk;
// TODO: See if we can get rid of the self here + learn what it's for
use prometheus_exporter::prometheus::{self, GaugeVec, Opts, register_gauge_vec};

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Cli {
    /// Mountpoints to grab stats for
    mountpoints: String,
    /// Port to listen on
    #[arg(short, long, default_value_t = 9899)]
    port: u32,
    /// Adjust the console log-level
    #[arg(long, short, value_enum, ignore_case = true, default_value = "Info")]
    log_level: btrfs_exporter::LogLevels,
    /// Opentelemetry endpoint
    #[cfg(feature = "otel")]
    #[arg(long, short, default_value = "http://127.0.0.1:4317")]
    opentelemetry: String,
}

/// Every state `btrfs scrub status` can report, plus "never" for a device with
/// no scrub on record. All are exported (one is 1, the rest 0).
const SCRUB_STATUSES: [&str; 5] = ["never", "running", "finished", "aborted", "interrupted"];

/// Counters exported as btrfs_scrub_bytes, with their `type` label.
const SCRUB_BYTES: [(&str, &str); 2] = [
    ("data_bytes_scrubbed", "data"),
    ("tree_bytes_scrubbed", "tree"),
];

/// Counters exported as btrfs_scrub_errors, with their `type` label. The rest
/// (extents, no_csum, csum_discards, last_physical) are not errors.
const SCRUB_ERRORS: [(&str, &str); 8] = [
    ("read_errors", "read"),
    ("csum_errors", "csum"),
    ("verify_errors", "verify"),
    ("super_errors", "super"),
    ("malloc_errors", "malloc"),
    ("uncorrectable_errors", "uncorrectable"),
    ("unverified_errors", "unverified"),
    ("corrected_errors", "corrected"),
];

/// The last (or current) scrub of one device, from `btrfs scrub status -R -d`.
#[derive(Debug, Clone, Default, PartialEq)]
struct ScrubStatus {
    status: String,
    /// Unix time the scrub started, or was last resumed
    start_time: Option<f64>,
    duration: Option<f64>,
    /// Raw counters, e.g. "csum_errors" or "data_bytes_scrubbed"
    counters: HashMap<String, f64>,
}

/// A single error counter for one device, e.g. `("sda", "write_io_errs") -> 3.0`.
///
/// `btrfs device stats` lines look like `[/dev/sda].write_io_errs   3`;
/// parsing yields the device name plus the stat name separately so callers
/// never have to split a joined string key back apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DeviceStat {
    device: String,
    stat: String,
}

/// Parse one `btrfs device stats` output line.
/// Returns `None` (and logs a warning) for malformed lines instead of
/// panicking, so one unexpected line can't take down the whole exporter.
#[tracing::instrument]
fn parse_btrfs_stats_line(line: &str) -> Option<(DeviceStat, f64)> {
    // Expected shape: "[/dev/<device>].<stat_name>   <value>"
    let (device_part, rest) = line.split_once(']')?;
    let device = device_part.rsplit('/').next().filter(|s| !s.is_empty())?;
    let rest = rest.strip_prefix('.')?;
    let (stat_name, value_str) = rest.split_once(char::is_whitespace)?;
    if stat_name.is_empty() {
        return None;
    }
    let value: f64 = value_str.trim().parse().ok()?;
    Some((
        DeviceStat {
            device: device.to_string(),
            stat: stat_name.to_string(),
        },
        value,
    ))
}

#[tracing::instrument]
fn parse_btrfs_stats(stats_output: &str) -> HashMap<DeviceStat, f64> {
    let mut device_stats = HashMap::new();
    for line in stats_output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match parse_btrfs_stats_line(line) {
            Some((key, value)) => {
                device_stats.insert(key, value);
            }
            None => error!("Skipping malformed btrfs stats line: {:?}", line),
        }
    }
    device_stats
}

/// Parse btrfs' `H:MM:SS` durations. It never prints days: hours just keep
/// counting past 24.
fn parse_scrub_duration(duration: &str) -> Option<f64> {
    let mut seconds = 0.0;
    let mut parts = 0;
    for part in duration.split(':') {
        seconds = seconds * 60.0 + f64::from(part.parse::<u32>().ok()?);
        parts += 1;
    }
    (parts == 3).then_some(seconds)
}

/// Parse `btrfs scrub status -R -d` output, keyed by device name.
/// Lines we don't know are ignored, so new btrfs-progs fields are harmless.
#[tracing::instrument]
fn parse_scrub_status(scrub_output: &str) -> HashMap<String, ScrubStatus> {
    let mut scrubs: HashMap<String, ScrubStatus> = HashMap::new();
    let mut current: Option<&mut ScrubStatus> = None;
    for line in scrub_output.lines() {
        let line = line.trim();
        // "Scrub device /dev/sda (id 1) history"
        if let Some(rest) = line.strip_prefix("Scrub device ") {
            current = rest
                .split_once(" (id ")
                .and_then(|(path, _)| path.rsplit('/').next())
                .filter(|device| !device.is_empty())
                .map(|device| scrubs.entry(device.to_string()).or_default());
            continue;
        }
        let Some(scrub) = current.as_deref_mut() else {
            continue;
        };
        if line == "no stats available" {
            scrub.status = "never".to_string();
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "Status" => scrub.status = value.to_string(),
            // Local time with no zone: fork_btrfs runs btrfs with TZ=UTC
            "Scrub started" | "Scrub resumed" => {
                match NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y") {
                    Ok(time) => scrub.start_time = Some(time.and_utc().timestamp() as f64),
                    Err(e) => error!("Skipping bad scrub time {:?}: {:?}", value, e),
                }
            }
            "Duration" => scrub.duration = parse_scrub_duration(value),
            _ => {
                if let Ok(count) = value.parse::<f64>() {
                    scrub.counters.insert(key.to_string(), count);
                }
            }
        }
    }
    scrubs
}

#[tracing::instrument]
async fn fork_btrfs(cmd: Vec<String>) -> Result<Option<String>> {
    let command_timeout = Duration::from_secs(30);
    let output = match timeout(
        command_timeout,
        Command::new(&cmd[0])
            .args(&cmd[1..])
            // Scrub times are printed in local time, without the zone
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            // Don't leave the command behind when the timeout drops it
            .kill_on_drop(true)
            .output(),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            error!("{:?} timed out after {:?}", cmd, command_timeout);
            return Ok(None);
        }
    };

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(Some(stdout.into_owned()));
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        error!("{:?} failed: {:?}", cmd, stderr);
    }
    Ok(None)
}

/// Run `btrfs <btrfs_args> <mountpoint>` for every mountpoint at once and
/// return the output of those that worked, and whether they all did.
#[tracing::instrument]
async fn run_for_mountpoints(mountpoints: &str, btrfs_args: &[&str]) -> (Vec<String>, bool) {
    let mut tasks = vec![];
    for mountpoint in mountpoints.split(',') {
        let mut cmd = vec!["/usr/bin/sudo".to_string(), "/usr/bin/btrfs".to_string()];
        cmd.extend(btrfs_args.iter().map(|arg| arg.to_string()));
        cmd.push(mountpoint.to_string());
        debug!("--> Spawning async task to run {:?}", cmd);
        tasks.push(tokio::spawn(fork_btrfs(cmd)));
    }

    let task_count = tasks.len();
    let mut outputs = vec![];
    for result in join_all(tasks).await {
        match result {
            Ok(Ok(output)) => outputs.extend(output),
            Ok(Err(e)) => error!("Task failed: {:?}", e),
            Err(e) => error!("Join error: {:?}", e),
        }
    }
    let all_worked = outputs.len() == task_count;
    (outputs, all_worked)
}

#[tracing::instrument]
async fn get_btrfs_stats(mountpoints: &str) -> HashMap<DeviceStat, f64> {
    let (outputs, _) = run_for_mountpoints(mountpoints, &["device", "stats"]).await;
    outputs
        .iter()
        .flat_map(|output| parse_btrfs_stats(output))
        .collect()
}

/// Scrub status per device, and whether every mountpoint could be read.
#[tracing::instrument]
async fn get_scrub_status(mountpoints: &str) -> (HashMap<String, ScrubStatus>, bool) {
    let (outputs, all_worked) =
        run_for_mountpoints(mountpoints, &["scrub", "status", "-R", "-d"]).await;
    let scrubs = outputs
        .iter()
        .flat_map(|output| parse_scrub_status(output))
        .collect();
    (scrubs, all_worked)
}

fn gauge_vec(name: &str, help: &str, labels: &[&str]) -> GaugeVec {
    GaugeVec::new(Opts::new(name, help), labels)
        .unwrap_or_else(|e| panic!("Bad gauge {name}: {e:?}"))
}

struct ScrubGauges {
    status: GaugeVec,
    start_time: GaugeVec,
    duration: GaugeVec,
    bytes: GaugeVec,
    errors: GaugeVec,
}

impl ScrubGauges {
    /// Not registered, so tests can make as many as they like.
    fn new() -> Self {
        Self {
            status: gauge_vec(
                "btrfs_scrub_status",
                "State of the last scrub: 1 for the current status, 0 for the others.",
                &["device", "status"],
            ),
            start_time: gauge_vec(
                "btrfs_scrub_start_time_seconds",
                "Unix time the last scrub started, or was last resumed.",
                &["device"],
            ),
            duration: gauge_vec(
                "btrfs_scrub_duration_seconds",
                "How long the last scrub ran, or has been running.",
                &["device"],
            ),
            bytes: gauge_vec(
                "btrfs_scrub_bytes",
                "Bytes read by the last scrub, by type (data, tree).",
                &["device", "type"],
            ),
            errors: gauge_vec(
                "btrfs_scrub_errors",
                "Errors counted by the last scrub, by type (csum, read, uncorrectable, ...).",
                &["device", "type"],
            ),
        }
    }

    fn all(&self) -> [&GaugeVec; 5] {
        [
            &self.status,
            &self.start_time,
            &self.duration,
            &self.bytes,
            &self.errors,
        ]
    }

    fn register(&self) {
        for gauge in self.all() {
            prometheus::register(Box::new(gauge.clone()))
                .expect("Failed to register a scrub gauge");
        }
    }

    /// `complete` is false when some mountpoint could not be read. The old
    /// values are kept then, so a failed command doesn't look like an unmount.
    fn update(&self, scrubs: &HashMap<String, ScrubStatus>, complete: bool) {
        if complete {
            // Drop devices that are no longer mounted
            for gauge in self.all() {
                gauge.reset();
            }
        }

        for (device, scrub) in scrubs {
            let device = device.as_str();
            if SCRUB_STATUSES.contains(&scrub.status.as_str()) {
                for status in SCRUB_STATUSES {
                    self.status
                        .with_label_values(&[device, status])
                        .set(f64::from(status == scrub.status));
                }
            } else {
                // No series at all is better than five zeros
                error!("{} scrub status {:?} not handled", device, scrub.status);
                for status in SCRUB_STATUSES {
                    let _ = self.status.remove_label_values(&[device, status]);
                }
            }
            if let Some(start_time) = scrub.start_time {
                self.start_time.with_label_values(&[device]).set(start_time);
            }
            if let Some(duration) = scrub.duration {
                self.duration.with_label_values(&[device]).set(duration);
            }
            for (gauge, kinds) in [
                (&self.bytes, SCRUB_BYTES.as_slice()),
                (&self.errors, SCRUB_ERRORS.as_slice()),
            ] {
                for (counter, kind) in kinds {
                    if let Some(value) = scrub.counters.get(*counter) {
                        gauge.with_label_values(&[device, kind]).set(*value);
                    }
                }
            }
        }
    }
}

#[tokio::main(flavor = "multi_thread")]
#[allow(clippy::await_holding_lock)]
async fn main() -> Result<(), anyhow::Error> {
    let args = Cli::parse();

    #[cfg(feature = "otel")]
    {
        opentelemetry::global::set_text_map_propagator(
            otel_sdk::propagation::TraceContextPropagator::new(),
        );

        // Build OTLP exporter for traces
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_endpoint(&args.opentelemetry)
            .build()?;

        // Create tracer provider with resource attributes
        let tracer_provider = otel_sdk::trace::SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(
                otel_sdk::Resource::builder()
                    .with_service_name("btrfs_exporter")
                    .with_attribute(opentelemetry::KeyValue::new(
                        "service.version",
                        env!("CARGO_PKG_VERSION"),
                    ))
                    .build(),
            )
            .build();

        let tracer = tracer_provider.tracer("btrfs_exporter");
        opentelemetry::global::set_tracer_provider(tracer_provider.clone());

        btrfs_exporter::setup_logging(args.log_level.into(), Some(tracer));

        // Add async signal handler for clean exit with tracer flush
        let provider_for_shutdown = tracer_provider.clone();
        tokio::spawn(async move {
            match signal::ctrl_c().await {
                Ok(()) => {
                    info!("Received SIGINT, shutting down");
                    if let Err(e) = provider_for_shutdown.shutdown() {
                        error!("Failed to shut down tracer provider: {:?}", e);
                    }
                    process::exit(0);
                }
                Err(e) => {
                    error!("Failed to listen for SIGINT: {:?}", e);
                }
            }
        });
    }

    #[cfg(not(feature = "otel"))]
    {
        btrfs_exporter::setup_logging(args.log_level.into());

        // Add async signal handler for clean exit
        tokio::spawn(async move {
            match signal::ctrl_c().await {
                Ok(()) => {
                    info!("Received SIGINT, shutting down");
                    process::exit(0);
                }
                Err(e) => {
                    error!("Failed to listen for SIGINT: {:?}", e);
                }
            }
        });
    }

    info!("Starting btrfs prometheus exporter on port {}", args.port);

    let bind_uri = format!("[::]:{}", args.port);
    let binding = bind_uri.parse().expect("Failed to parse bind URI");
    let exporter =
        prometheus_exporter::start(binding).expect("Failed to start prometheus exporter");

    // https://btrfs.readthedocs.io/en/latest/btrfs-device.html#device-stats
    let labels = vec!["device"];
    let corruption_errs = register_gauge_vec!(
        "btrfs_corruption_errs",
        "A block checksum mismatched or a corrupted metadata header was found.",
        &labels
    )
    .expect("Failed to register btrfs_corruption_errs gauge");
    let flush_io_errs =
        register_gauge_vec!(
            "btrfs_flush_io_errs",
            concat!(
                "Number of failed writes with the FLUSH flag set. The flushing is a method of forcing a particular order between write ",
                "requests and is crucial for implementing crash consistency. In case of btrfs, all the metadata blocks must be permanently ",
                "stored on the block device before the superblock is written.",
            ),
            &labels
        ).expect("Failed to register btrfs_flush_io_errs gauge");
    let generation_errs = register_gauge_vec!(
        "btrfs_generation_errs",
        "The block generation does not match the expected value (eg. stored in the parent node).",
        &labels
    )
    .expect("Failed to register btrfs_generation_errs gauge");
    let read_io_errs =
        register_gauge_vec!(
            "btrfs_read_io_errs",
            "Failed reads to the block devices, means that the layers beneath the filesystem were not able to satisfy the read request.",
            &labels
        ).expect("Failed to register btrfs_read_io_errs gauge");
    let write_io_errs =
        register_gauge_vec!(
            "btrfs_write_io_errs",
            "Failed writes to the block devices, means that the layers beneath the filesystem were not able to satisfy the write request.",
            &labels,
        ).expect("Failed to register btrfs_write_io_errs gauge");

    let scrub_gauges = ScrubGauges::new();
    scrub_gauges.register();

    // Note: wait_request() blocks until a request arrives, then returns a guard.
    // The guard is held across the await, but this is intentional - we need to hold the guard
    // while collecting and setting metrics, then drop it to send the response.
    loop {
        let guard = exporter.wait_request();

        // Collect stats on-demand after receiving the scrape request
        let (stats_hash, (scrubs, scrubs_complete)) = tokio::join!(
            get_btrfs_stats(&args.mountpoints),
            get_scrub_status(&args.mountpoints)
        );
        debug!("Stats collected: {:?} {:?}", stats_hash, scrubs);
        scrub_gauges.update(&scrubs, scrubs_complete);

        // Update gauges with collected stats
        for (stat, err_count) in &stats_hash {
            let stat_gauge: Option<&GaugeVec> = match stat.stat.as_str() {
                "corruption_errs" => Some(&corruption_errs),
                "flush_io_errs" => Some(&flush_io_errs),
                "generation_errs" => Some(&generation_errs),
                "read_io_errs" => Some(&read_io_errs),
                "write_io_errs" => Some(&write_io_errs),
                _ => {
                    error!("{} stat not handled", stat.stat);
                    None
                }
            };
            if let Some(stat_gauge_value) = stat_gauge {
                stat_gauge_value
                    .with_label_values(&[stat.device.as_str()])
                    .set(*err_count);
            }
        }
        info!(
            "{} btrfs stats and {} scrub statuses collected and served",
            stats_hash.len(),
            scrubs.len()
        );
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    // Note this useful idiom: importing names from outer (for mod tests) scope.
    use super::*;

    fn device_stat(device: &str, stat: &str) -> DeviceStat {
        DeviceStat {
            device: device.to_string(),
            stat: stat.to_string(),
        }
    }

    #[test]
    fn test_parsing_btrfs_errs() {
        let btrfs_error_output = "[/dev/sdb].write_io_errs    0
[/dev/sdb].read_io_errs     0
[/dev/sdc].write_io_errs    69";
        let mut expected_stats_map: HashMap<DeviceStat, f64> = HashMap::new();
        expected_stats_map.insert(device_stat("sdb", "write_io_errs"), 0.0);
        expected_stats_map.insert(device_stat("sdb", "read_io_errs"), 0.0);
        expected_stats_map.insert(device_stat("sdc", "write_io_errs"), 69.0);
        assert_eq!(expected_stats_map, parse_btrfs_stats(btrfs_error_output));
    }

    #[test]
    fn test_malformed_lines_are_skipped_not_panics() {
        // Malformed lines must be skipped; previously every one of these
        // would have panicked on indexing or .expect().
        for bad_line in [
            "",
            "   ",
            "garbage without brackets",
            "[/dev/sda].write_io_errs",        // missing value
            "[/dev/sda] write_io_errs 3",      // missing dot separator
            "[/dev/sda].write_io_errs banana", // non-numeric value
            "[/dev/].write_io_errs 3",         // missing device name
            "[/dev/sda]. 3",                   // missing stat name
            ".write_io_errs 3",                // missing device part
        ] {
            assert_eq!(
                None,
                parse_btrfs_stats_line(bad_line),
                "line should be rejected: {:?}",
                bad_line
            );
        }
        // ... and a valid line next to garbage still parses.
        let mixed = "garbage line\n[/dev/nvme0n1].read_io_errs    42\n[/dev/].oops\n";
        let mut expected: HashMap<DeviceStat, f64> = HashMap::new();
        expected.insert(device_stat("nvme0n1", "read_io_errs"), 42.0);
        assert_eq!(expected, parse_btrfs_stats(mixed));
    }

    #[test]
    fn test_device_names_with_underscores_survive() {
        // The old "device_stat" string-key scheme split on '_' and
        // mis-attributed stats for devices containing underscores.
        let output = "[/dev/mapper/vg_data-lv0].write_io_errs    7";
        let stats = parse_btrfs_stats(output);
        assert_eq!(
            Some(&7.0),
            stats.get(&device_stat("vg_data-lv0", "write_io_errs"))
        );
    }

    #[test]
    fn test_parsing_scrub_status() {
        let output = "UUID:             d620b1cc-69b7-4094-9990-07283dcdda16

Scrub device /dev/nvme2n1 (id 1) history
Scrub started:    Fri Jan  1 03:17:37 2027
Status:           finished
Duration:         0:07:21
\tdata_extents_scrubbed: 947775
\tdata_bytes_scrubbed: 49904062464
\ttree_bytes_scrubbed: 1009352704
\tcsum_errors: 2
\tuncorrectable_errors: 1

Scrub device /dev/mapper/vg_data-lv0 (id 2) status
Scrub resumed:    Mon Dec 28 16:37:08 2026
Status:           running
Duration:         30:00:01
\tcsum_errors: 0
";
        let scrubs = parse_scrub_status(output);
        assert_eq!(2, scrubs.len());

        let finished = &scrubs["nvme2n1"];
        assert_eq!("finished", finished.status);
        assert_eq!(Some(1798773457.0), finished.start_time);
        assert_eq!(Some(441.0), finished.duration);
        assert_eq!(49904062464.0, finished.counters["data_bytes_scrubbed"]);
        assert_eq!(2.0, finished.counters["csum_errors"]);
        assert_eq!(1.0, finished.counters["uncorrectable_errors"]);

        let running = &scrubs["vg_data-lv0"];
        assert_eq!("running", running.status);
        assert_eq!(Some(1798475828.0), running.start_time);
        assert_eq!(Some(108001.0), running.duration);
        assert_eq!(0.0, running.counters["csum_errors"]);
    }

    #[test]
    fn test_never_scrubbed_device() {
        let output = "UUID:             8ed9ddc5-ef5f-4632-885b-5a5c8efd0dc8

Scrub device /dev/loop1 (id 1) 
\tno stats available
";
        let expected = HashMap::from([(
            "loop1".to_string(),
            ScrubStatus {
                status: "never".to_string(),
                ..Default::default()
            },
        )]);
        assert_eq!(expected, parse_scrub_status(output));
    }

    #[test]
    fn test_bad_scrub_values_are_skipped_not_panics() {
        let output = "Status: orphan line before any device
Scrub device /dev/ (id 1) history
Status: finished
Scrub device /dev/sda (id 1) history
Scrub started:    not a date
Duration:         1:xx:00
\tcsum_errors: banana
Status:           aborted
";
        let scrubs = parse_scrub_status(output);
        assert_eq!(1, scrubs.len());
        assert_eq!("aborted", scrubs["sda"].status);
        assert_eq!(None, scrubs["sda"].start_time);
        assert_eq!(None, scrubs["sda"].duration);
        assert!(scrubs["sda"].counters.is_empty());
    }

    /// Number of series a gauge exports
    fn series(gauge: &GaugeVec) -> usize {
        use prometheus_exporter::prometheus::core::Collector;
        gauge
            .collect()
            .iter()
            .map(|family| family.get_metric().len())
            .sum()
    }

    fn running_scrub() -> HashMap<String, ScrubStatus> {
        parse_scrub_status(
            "Scrub device /dev/sda (id 1) status
Scrub started:    Mon Dec 28 16:37:08 2026
Status:           running
Duration:         0:00:10
\tdata_extents_scrubbed: 7
\tdata_bytes_scrubbed: 4096
\tcsum_errors: 3
\tno_csum: 12
\tcsum_discards: 1
\tlast_physical: 129399521280
",
        )
    }

    #[test]
    fn test_scrub_gauges_follow_the_status() {
        let gauges = ScrubGauges::new();
        let mut scrubs = running_scrub();
        gauges.update(&scrubs, true);
        let status = |s: &str| gauges.status.with_label_values(&["sda", s]).get();
        assert_eq!(1.0, status("running"));
        assert_eq!(0.0, status("finished"));
        assert_eq!(3.0, gauges.errors.with_label_values(&["sda", "csum"]).get());
        let data = gauges.bytes.with_label_values(&["sda", "data"]).get();
        assert_eq!(4096.0, data);
        // Counters that are neither bytes nor errors are left out
        assert_eq!(1, series(&gauges.bytes));
        assert_eq!(1, series(&gauges.errors));

        scrubs.get_mut("sda").unwrap().status = "finished".to_string();
        gauges.update(&scrubs, true);
        assert_eq!(0.0, status("running"));
        assert_eq!(1.0, status("finished"));
    }

    #[test]
    fn test_failed_collection_keeps_values_but_unmount_drops_them() {
        let gauges = ScrubGauges::new();
        gauges.update(&running_scrub(), true);

        gauges.update(&HashMap::new(), false);
        assert_eq!(SCRUB_STATUSES.len(), series(&gauges.status));
        assert_eq!(1, series(&gauges.start_time));

        gauges.update(&HashMap::new(), true);
        for gauge in gauges.all() {
            assert_eq!(0, series(gauge));
        }
    }

    #[test]
    fn test_unknown_scrub_status_exports_no_status() {
        let gauges = ScrubGauges::new();
        let mut scrubs = running_scrub();
        for status in ["paused", ""] {
            // Both after a known status with a failed collection, and clean
            for complete in [false, true] {
                gauges.update(&running_scrub(), true);
                scrubs.get_mut("sda").unwrap().status = status.to_string();
                gauges.update(&scrubs, complete);
                assert_eq!(0, series(&gauges.status));
                assert_eq!(1, series(&gauges.errors));
            }
        }
    }

    #[tokio::test]
    async fn test_failed_command_is_reported() {
        let ok = fork_btrfs(vec!["/bin/true".to_string()]).await.unwrap();
        assert_eq!(Some(String::new()), ok);
        let failed = fork_btrfs(vec!["/bin/false".to_string()]).await.unwrap();
        assert_eq!(None, failed);
    }
}
