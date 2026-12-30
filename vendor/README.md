# Vendored crates

Patched for the multi-card firmware. Each directory was imported unchanged in one
commit; local changes follow in later commits (`git log -- vendor/<crate>`).

| Directory | Source |
|---|---|
| `trussed` | <https://github.com/solokeys/trussed> at `2ea719b28245f0e68960e99aab16131f7f14d8ff` |
| `apdu-dispatch` | <https://github.com/solokeys/apdu-dispatch> at `730af3a3b0168741a65a2b5f472f99ac5e620216` |
| `usbd-ccid` | crates.io 0.4.0 (<https://github.com/trussed-dev/usbd-ccid>) |

All three are licensed Apache-2.0 OR MIT; the license texts are in each directory.
