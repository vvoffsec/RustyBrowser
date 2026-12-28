# Changed copies of other projects

- `ipc-channel`: version 0.23.2 from https://github.com/servo/ipc-channel, under the MIT or Apache 2.0 license. The changes are `src/platform/windows/broker.rs`, the code that uses it in `src/platform/windows/mod.rs`, and the lines that make it public. The tests and benchmarks are left out. The reason is in [the sandbox notes](../docs/sandbox-plan.md).
