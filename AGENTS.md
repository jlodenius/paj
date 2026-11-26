# Paj

Do regular feature work and fixes on `master`. Run the relevant checks, then push directly to
`origin/master` without force. Use a feature branch only when explicitly requested or for an
experiment you might discard.

- After any `.ts` edits, always run `npm run format` from the repository root.
- For development checks, see [Development](docs/development.md#development). Run lifecycle tests
  without inherited `PAJ_*` session variables and with a private `TMUX_TMPDIR`.
