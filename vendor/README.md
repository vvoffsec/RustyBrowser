# Changed copies of other projects

- `ipc-channel`: version 0.23.2 from https://github.com/servo/ipc-channel, under the MIT or Apache 2.0 license. The changes are `src/platform/windows/broker.rs`, the code that uses it in `src/platform/windows/mod.rs`, the lines that make it public, and the `Drop` of `OsIpcReceiverSet`. The tests and benchmarks are left out. The reason is in [the sandbox notes](../docs/sandbox-plan.md).
- `surfman`: version 0.14.0 from https://github.com/servo/surfman, under the MIT, Apache 2.0 or MPL 2.0 license. The change is in `src/angle/device.rs`: on Windows, the original picks the software renderer on computers that only have Intel graphics. The examples are left out.
