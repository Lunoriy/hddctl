# Fault injection (tests only)

The deterministic hook is compiled only with `--features test-faults`; normal builds use a no-op stub. Set `HDDCTL_FAULT` to a comma-separated list of `op:ERRNO[:RATE]` entries:

- `op`: `read`, `write`, `fsync`, `flush`, `fallocate`, `rename`, or `statfs`.
- `ERRNO`: `EIO` (alias `EXIO`), `ENOSPC`, `EBADMSG`, `EROFS`, `EACCES`, `ENOENT`, `ENODEV`, `ENOTCONN`, `EXDEV`, `EINVAL`, or a positive numeric errno.
- `RATE`: optional value with `0 < RATE <= 1`; the rule fails every `round(1 / RATE)`th call. The default is `1`, which fails every call.

Examples: `write:EIO:0.2`, `read:EIO`, `fsync:EIO`, `fallocate:ENOSPC`, `rename:EXIO`, `statfs:EIO`. Counters are per hddctl process.

`scripts/fault-inject.sh` sets up loop-backed `dm-flakey`, `dm-error`, `dm-delay`, and `dm-linear` targets plus `scsi_debug` disks; set `HDDCTL_FAULT_DIR` to choose its state directory. The root integration tests print an explicit `SKIP: <reason>` line when prerequisites are missing; `HDDCTL_REQUIRE_FAULTS=1` turns a skip into a failure.
