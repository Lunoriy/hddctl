# Owner's notes

[Back to README](../README.md)

This page keeps notes from the README that read like product copy. The README stays short.

## Dashboard

The dashboard shows each disk's spin state, temperature, free space, and read and write heat over the last three minutes. It names its heat source: `bpftrace` with root and `contrib/bpftrace/disk-io.bt`, or `/proc/diskstats` as the fallback. `watch` records opens, SMART samples, and I/O. `scrub` rechecks file hashes beside `watch` so bitrot does not wait for a full verify. `lose` prints what a failed disk would take with it. `wrapped` summarizes a year of disk activity.

## Placement and wake goals

The original README said hddctl "keeps one show on one disk" and "wakes a disk only for the show you open". The code does not enforce show placement. It also does not wake a disk when a file opens. Tests cover `wake SHOW` mounting one disk and cold disks staying unprobed until `wake SHOW`. For that reason, the README states only the tested behavior.
