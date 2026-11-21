# paj

`paj` provides local session discovery, agent-to-agent messaging, and an editor bridge for the
[Pi coding agent](https://github.com/earendil-works/pi).

## Install

Requires Pi and a Rust toolchain. Subagents also require `tmux` and Python 3.

Install the CLI and the Pi extension/skills separately:

```sh
cargo install --git https://github.com/jlodenius/paj --locked
pi install git:github.com/jlodenius/paj
```

Keep `paj` on your `PATH`, then run `/reload` in already-open Pi sessions.

### NixOS

For NixOS with Home Manager, add the GitHub flake input:

```nix
inputs.paj = {
  url = "github:jlodenius/paj";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

In your Home Manager user configuration, with `inputs` available in the module scope:

```nix
home.packages = [inputs.paj.packages.${pkgs.stdenv.hostPlatform.system}.default];
home.file.".pi/agent/extensions/paj".source = "${inputs.paj}/extensions/paj";
home.file.".pi/agent/skills/paj".source = "${inputs.paj}/skills/paj";
home.file.".pi/agent/skills/paj-subagents".source = "${inputs.paj}/skills/paj-subagents";
```

The flake includes `tmux` and Python 3. Rebuild NixOS, then run `/reload` in Pi. Skip `pi install`;
Home Manager loads the extension and skills.

## Send a first message

Open two Pi sessions and run `/agent-name` in the first. In the second, run `/agents all` to find
it, then use `/agent-send <agent> Hello from Paj` with its name. Check that the message arrives in
the first session.

## Shared settings

Paj, Captain, and Voice use `~/.pi/agent/paj.json` (or `paj.json` in `PI_CODING_AGENT_DIR`).
Merge the sections you need without replacing the others. Edit the source of a declaratively
managed symlink. Upgrade older extensions before adding new sections.
See [subagent model defaults](docs/reference.md#model-defaults).

## Shared runtime

Paj defaults to `$XDG_RUNTIME_DIR/paj`. If you override it, use the same short, absolute,
private `PAJ_RUNTIME_DIR` in Pi, the CLI, and any services that use Paj. For browser control,
see [RC service setup](https://github.com/jlodenius/paj-rc#pair).

### Read received messages in pages

**Upgrading from before paged reads?** Upgrade all participants together and use a new, empty
private runtime. Old messages stay in the old runtime; reconcile outstanding work before switching.
See the [message read and cutover reference](docs/reference.md#read-received-messages-in-pages).

## Companion projects

- [paj-captain](https://github.com/jlodenius/paj-captain) delegates to main agents and tracks work.
- [paj-rc](https://github.com/jlodenius/paj-rc) controls main Pi sessions from a private browser.
- [paj.nvim](https://github.com/jlodenius/paj.nvim) sends editor context to Pi for questions and
  reviews.
- [paj-voice](https://github.com/jlodenius/paj-voice) adds voice to Pi; Paj is optional.

## Reference

- [Agent messaging](skills/paj/SKILL.md) and [owned subagents](skills/paj-subagents/SKILL.md)
- [Inspection, CLI message commands, troubleshooting, and development](docs/reference.md)
