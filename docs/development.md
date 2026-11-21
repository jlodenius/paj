# Troubleshooting and development

[Back to setup](../README.md).

## Editor bridge troubleshooting

If Pi reports that the editor socket path is too long, use a shorter shared private
`PAJ_RUNTIME_DIR` for the editor bridge. Session discovery and messaging remain available even
when the editor bridge cannot start. JSON session listings omit `bridgeSocket` if no socket node
exists at the registered path. A listed node is not a guarantee that a listener is responding.

## Development

```sh
cargo fmt --check
cargo test --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
npm ci
npm run typecheck
npm test
./tests/lifecycle-recovery.sh
./tests/tmux-agent.sh
```

Run isolated live inspection checks with installed Pi and Paj:

```sh
PAJ_INSPECTION_PI_BIN=$(command -v pi) \
  PAJ_INSPECTION_PAJ_BIN=$(command -v paj) npm test
```
