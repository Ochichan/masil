# Performance observations, 2026-12-05

The [machine-readable selected metrics](performance-2026-12-05.json) record
binary and harness hashes, workload parameters and per-round measurements for
`masil` revision `9a72f9d` after the core and agent optimization passes in
[PR #3](https://github.com/Ochichan/masil/pull/3) and
[PR #4](https://github.com/Ochichan/masil/pull/4). They omit raw process
commands and temporary paths. The SHA-256 digests of the raw local reports are
recorded in the published summary. [Reproduction instructions](validation.md)
use the same tracked measurement tools as the earlier
[2026-11-18 report](performance-2026-11-18.md).

## Terminal comparison

The official [Herdr 0.9.5 release](https://github.com/herdrdev/herdr/releases/tag/v0.9.5)
macOS arm64 binary was downloaded into a temporary directory and checked
against its published SHA-256
(`fb77c2232a05a8035421382c894392f4174e4e38a18e48af3dd0290157c3a7e2`). Its API
protocol was 22. The installed Herdr binary and user configurations were not
changed.

The macOS arm64 run used two alternating rounds: masil then Herdr, followed by
Herdr then masil. Each round/product used ten startup samples, 100 input RTT
samples, five-second idle intervals and two five-second paced-output repeats
at approximately 1 MiB/s aggregate. The burst size was 1 MiB. Counts were 1,
15 and 50 panes in separate windows/tabs, not 50 simultaneously visible splits.
Both active and hidden fixture grids were 93×39, with a 120×40 host PTY.

All four runs completed with matching grids and stable binary, harness and
host metadata. Output used ASCII scrolling with product-default history
retention. The masil core ran without its agent management layer. No actual
provider, model, remote connection or native integration was exercised.

| Measure | masil core (`9a72f9d`) | Herdr 0.9.5 |
| --- | --- | --- |
| 50-pane idle server RSS | 4.61–4.64 MiB | 27.52–27.56 MiB |
| 50-pane paced-output server RSS | 17.53–17.75 MiB | 77.22–77.38 MiB |
| Input RTT median | 2.59–2.90 ms | 3.54–4.23 ms |
| Input RTT P99 | 3.41–3.68 ms | 4.83–6.29 ms |
| Single-pane paced-output CPU | 1.39–1.88% | 1.56–2.43% |
| 50-pane paced-output CPU | 0.86–1.39% | 6.91–9.50% |

Compared with the [2026-11-18](performance-2026-11-18.md) baseline on the same
harness and geometry, `masil` core's single-pane paced-output CPU dropped from
4.63–5.16% to 1.39–1.88%, 50-pane paced-output CPU dropped from 4.32–4.84% to
0.86–1.39%, and 50-pane paced-output server RSS dropped from 41.52–41.72 MiB to
17.53–17.75 MiB.

Ranges cover observed rounds/repeats, not confidence intervals. Host load
averages were non-idle during this desktop run (20.84 at start, 7.15 at end),
which elevates absolute RTT on both products while alternating order isolates
relative behavior. CPU is a percentage of one logical core; it uses process CPU
accounting, not whole-machine utilization. RSS is not PSS and shared pages can
be double-counted. RTT ends when the host PTY supplies a marker reconstructed
by pyte, not at physical monitor presentation. Output completion proves fixture
PTY writes, not complete rendering.

These short smoke-profile results are not budget-eligible. Normal host activity,
short intervals, warm caches and default scrollback policies limit
interpretation. Neither comparison establishes full-product superiority or a
language-level performance advantage.

## Resident management features

A separate masil-only run enabled inbox and coordinator, started 1, 15 and 50
synthetic agents with explicit test detection rules, queried their list ten
times, and opened the full-screen desk. Each resident sample lasted five
seconds.

| Synthetic agents | List median | Core RSS / CPU | Coordinator RSS / CPU | Desk RSS / CPU |
| --- | ---: | ---: | ---: | ---: |
| 1 | 4.14 ms | 5.86 MiB / 0.00% | 10.27 MiB / 0.00% | 10.42 MiB / 0.20% |
| 15 | 5.17 ms | 6.34 MiB / 0.00% | 11.81 MiB / 0.00% | 11.02 MiB / 0.40% |
| 50 | 7.56 ms | 7.19 MiB / 0.40% | 15.47 MiB / 0.20% | 12.14 MiB / 0.40% |

The summary records core, coordinator and desk RSS/CPU separately, plus all
list latency samples. It excludes synthetic child processes and transient CLI
process memory. This establishes a reproducible measurement path for resident
features and does not qualify native callbacks, model/network latency, SSH,
every terminal/IME, or equivalent Herdr management overhead.
