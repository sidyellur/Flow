# Fast-forward submission as history grows

This [benchmark](history.py) checks the common case in [issue #6](https://github.com/sidyellur/Flow/issues/6). One server workspace edits a file and submits directly to `main` after each save. A bounded history read asks for the latest 20 entries at that revision.

## Results

Each cell gives median / p95 milliseconds across the last 100 requests of that type at each depth. Counts exclude the initial empty commit. The raw [0.4.0 samples](results/history-before.json) and [updated samples](results/history-after.json) include each measured request.

| Saves | Submit before | Submit after | History before | History after |
| ---: | ---: | ---: | ---: | ---: |
| 100 | 6.288 / 11.673 | 2.838 / 5.152 | 2.757 / 6.545 | 0.965 / 1.439 |
| 1,000 | 17.344 / 24.542 | 2.624 / 3.669 | 9.602 / 14.777 | 0.984 / 1.275 |
| 2,000 | 28.185 / 41.589 | 2.537 / 4.759 | 16.630 / 26.570 | 0.934 / 1.429 |

At 2,000 saves the median submission dropped from 28.2 to 2.5 ms and the median history read from 16.6 to 0.9 ms. Both remained close to their 100-save latency on the updated server.

## Scope

- The two release servers ran sequentially on a Debian 13 machine with a four-CPU quota. Each used a new repository on the same disposable PostgreSQL 17.12 database, with existing benchmark data. The 0.4.0 server from `330d355` ran first. PostgreSQL refreshed statistics during that run. Planner choices, warm caches, unrelated CPU load and changes in database size can affect these numbers. A larger sample across systems would help quantify the effect.
- The Python 3.12 client reused a loopback HTTP connection. Each submission included the expected workspace and branch heads and a fresh retry key. A matching response was required. For each measured history read the benchmark verified the ordered IDs and parents. It also checked the actual branch head and file bytes at each depth.
- The clock includes HTTP, JSON and server work. Creating the repository, uploading two alternating blobs, saving changes and checking answers are outside the timed requests. Read timings include the shorter responses from the first few saves. The test measures client latency with one writer. It does not directly measure lock duration or concurrent submissions.
- A direct fast-forward can use the recent-ancestor lookup. A linear prefix can satisfy an unfiltered history request quickly. More complex graphs and filters can still need full traversal.

## Reproduce

Follow the [server benchmark setup](README.md#run-it) using disposable data. Run each release server separately with `FLOW_URL` pointed at it and `FLOW_TOKEN` set to its test administrator credential. Run the same current driver for both builds, replacing the output name each time.

```sh
mkdir -p results
python3 benchmarks/history.py --depths 100 1000 2000 --window 100 --limit 20 \
    --out results/history.json
```

For a quick correctness check use `--depths 4 12 20 --window 4 --limit 6`. Each run leaves its new repository in the test database.
