# btrfs_exporter

Export useful btrfs filesystem counters to prometheus.

## Run example

```shell
cooper@home1:~/repos/btrfs_exporter$ ./target/debug/btrfs_exporter -vvvvv /cesspool,/data
[2022-07-04T20:07:07Z INFO  btrfs_exporter] Starting btrfs prometheus exporter on port 9899
[2022-07-04T20:07:07Z DEBUG tiny_http] Server listening on 0.0.0.0:9899
[2022-07-04T20:07:07Z INFO  prometheus_exporter] exporting metrics to http://0.0.0.0:9899/metrics
[2022-07-04T20:07:07Z DEBUG tiny_http] Running accept thread
[2022-07-04T20:07:10Z DEBUG btrfs_exporter] --> Running ["/usr/bin/sudo", "/usr/bin/btrfs", "device", "stats", "/cesspool"]
[2022-07-04T20:07:10Z DEBUG btrfs_exporter] --> Running ["/usr/bin/sudo", "/usr/bin/btrfs", "device", "stats", "/data"]
[2022-07-04T20:07:10Z DEBUG btrfs_exporter] Stats collected: {"sdb_write_io_errs": 0.0, "sdc_read_io_errs": 0.0, "sdd_generation_errs": 0.0, "sdd_read_io_errs": 0.0, "sdc_write_io_errs": 0.0, "sdc_generation_errs": 0.0, "sdd_write_io_errs": 0.0, "sdb_flush_io_errs": 0.0, "sdb_generation_errs": 0.0, "sdd_flush_io_errs": 0.0, "sdb_corruption_errs": 0.0, "sdc_corruption_errs": 0.0, "sdb_read_io_errs": 0.0, "sdd_corruption_errs": 0.0, "sdc_flush_io_errs": 0.0}
[2022-07-04T20:07:10Z INFO  btrfs_exporter] 15 btrfs stats collected and served
```

## Example Stats exported per device
```shell
# HELP btrfs_generation_errs BTRFS Generation Errors
# TYPE btrfs_generation_errs gauge
btrfs_generation_errs{device="sdb"} 0
btrfs_generation_errs{device="sdc"} 0
btrfs_generation_errs{device="sdd"} 0
# HELP btrfs_read_io_errs BTRFS Read IO Errors
# TYPE btrfs_read_io_errs gauge
btrfs_read_io_errs{device="sdb"} 0
btrfs_read_io_errs{device="sdc"} 0
btrfs_read_io_errs{device="sdd"} 0
# HELP btrfs_write_io_errs BTRFS Write IO Errors
# TYPE btrfs_write_io_errs gauge
btrfs_write_io_errs{device="sdb"} 0
btrfs_write_io_errs{device="sdc"} 0
btrfs_write_io_errs{device="sdd"} 0
```

## Scrub metrics

From `btrfs scrub status -R -d`, per device, for the last (or running) scrub:

| Metric | Labels | Meaning |
|---|---|---|
| `btrfs_scrub_status` | `device`, `status` | 1 for the current status, 0 for the others: `never`, `running`, `finished`, `aborted`, `interrupted` |
| `btrfs_scrub_start_time_seconds` | `device` | Unix time it started, or was last resumed |
| `btrfs_scrub_duration_seconds` | `device` | How long it ran, or has been running |
| `btrfs_scrub_bytes` | `device`, `type` | Bytes read: `data`, `tree` |
| `btrfs_scrub_errors` | `device`, `type` | Errors found: `read`, `csum`, `verify`, `super`, `malloc`, `uncorrectable`, `unverified`, `corrected` |

- btrfs only remembers the last scrub, so a cancelled one replaces the record of
  an earlier clean one.
- A device that has never been scrubbed has only `btrfs_scrub_status`, with
  `status="never"` at 1.
- An unmounted device's scrub series disappear, so alerts on them stop covering
  it. If a btrfs command fails, the last values are kept and the error is logged.
- The other raw counters are not exported: `data_extents_scrubbed`,
  `tree_extents_scrubbed`, `no_csum`, `csum_discards` and `last_physical`.

btrfs prints scrub times in local time without the zone, so the exporter runs
`sudo btrfs` with `TZ=UTC`. Default classic sudo and sudo-rs both pass `TZ`
through. If your sudoers removes it (`Defaults env_check -= "TZ"`), start times
are off by your UTC offset; `Defaults env_keep += "TZ"` puts it back.

Example: devices with no clean scrub started in the last 40 days. Devices never
scrubbed match at once. A device with an older clean scrub gets 7 days for a new
one to run, or to be cancelled and redone, before it matches.

```promql
max by (instance, device) (btrfs_scrub_status)
unless on (instance, device) (
  last_over_time((btrfs_scrub_start_time_seconds and on (instance, device) btrfs_scrub_status{status="finished"} == 1)[7d:1h])
  > time() - 40 * 86400
)
```

## Tracing

- This exporter emits OpenTelemetry traces and spans via `tracing`.
- Spans are exported using the OTLP/gRPC protocol via `opentelemetry-otlp`.
- Point `--opentelemetry` to your OTLP collector endpoint (default `http://127.0.0.1:4317`). Works with OpenTelemetry Collector, Jaeger (OTLP enabled), Tempo, etc.
- Uses W3C TraceContext propagation; your chosen backend will display spans for instrumented operations.
- Clean shutdown flushes spans on `SIGINT`.

Example: btrfs_exporter --opentelemetry http://127.0.0.1:4317 /mnt/btrfs
