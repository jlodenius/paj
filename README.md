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

## Model defaults

Subagents inherit the parent model by default. To route by model family, add `subagents` to
[`paj.json`](#shared-settings):

```json
{
  "subagents": {
    "model": {
      "rules": [
        { "parentFamily": "astra", "childFamily": "sol" },
        { "parentFamily": "fable", "childFamily": "opus" }
      ],
      "provider": "same",
      "version": "latest",
      "fallback": "inherit"
    }
  }
}
```

Adjust the family rules to your models. Rules select the latest available child family on the same
provider. Use `/subagent-model` in Pi to inspect the choice.

## Shared settings

Paj, Captain, and Voice use `~/.pi/agent/paj.json` by default, or `paj.json` in
`PI_CODING_AGENT_DIR` if set. Merge the `subagents`, `captain`, or `voice` section you need,
preserving the others. If the file is a declaratively managed symlink, edit its source.

Older Paj extensions reject these additional sections. Upgrade the affected packages and restart
Pi sessions when migrating the live file.

## Usage

Pi sessions register automatically. Use `/agents all` to find agents,
`/agent-send <agent> <message>` to send a message, and `/subagents` to inspect children.
Agents can use `inspect_agent` to observe live progress without prompting the target. Access is
ownership-checked; hidden reasoning and raw tool payloads are excluded. Visible text may still be
sensitive and becomes part of the inspecting agent's model context. Explicitly enabled Captain may
also observe another main's recorded child, without gaining control rights. See
[Captain mode](https://github.com/jlodenius/paj-captain#usage) for when it stays enabled. Upgrade the
Paj CLI, the inspecting and target extensions, and Captain together; unsupported peers reject the
added scope.

Capability is recorded in private live registry state and rechecked around asynchronous reads. This
uses Paj's existing same-OS-user trust boundary: it does not defend against a malicious same-user
shell or extension that can rewrite runtime state.

From the terminal:

```sh
paj session list --all
paj gc --stale-after 60
paj --help
```

Set `PAJ_PROJECT_DIRS` to comma-separated project search roots; the default is `~/Development`.

### Shared runtime

The Paj CLI and Pi extension use `$XDG_RUNTIME_DIR/paj` by default. To override it, set the same
short, absolute, private `PAJ_RUNTIME_DIR` for all Pi sessions, CLI calls, and any services that use Paj.
For an existing runtime upgrade to paged reads, see [the cutover steps below](#read-received-messages-in-pages).
If you use browser control, follow [the paj-rc service setup notes](https://github.com/jlodenius/paj-rc#pair)
so it uses the same runtime.

If Pi reports that the editor socket path is too long, use a shorter shared private
`PAJ_RUNTIME_DIR` for the editor bridge. Session discovery and messaging remain available even
when the editor bridge cannot start. JSON session listings omit `bridgeSocket` if no socket node
exists at the registered path. A listed node is not a guarantee that a listener is responding.

### Look up one received message

```sh
paj --json message get <recipient-paj-uuid> <message-uuid>
```

Both arguments must be full UUIDs. The command looks only for that message in the specified Paj
registration's inbox and archive, including acknowledged and superseded records that are still
retained. It uses the same private runtime and same-OS-user access as `message pending` and
`message history`. It does not acknowledge messages, modify the runtime, or require a message index.

The command always emits one compact JSON line on success: `{"status":"ok","message":{...}}` for a
match, or `{"status":"not-found"}` if neither location has the record. Both exit 0. Invalid arguments,
I/O errors, invalid records, or records exceeding the 2 MiB input or 1 MiB response limit exit
nonzero without a JSON result. The response limit includes the trailing newline.

### Read received messages in pages

```sh
paj --json message read <recipient-paj-uuid> --limit 128
paj --json message read <recipient-paj-uuid> --after <nextCursor>
```

`message read` takes one full Paj session UUID, not a name, prefix or Pi session ID. It uses the
same private local runtime and same-OS-user access as `message pending` and `message history`.
It includes both pending and archived messages, including superseded messages, in acceptance order.
It does not acknowledge anything or store a reader's progress. The original command interfaces and
normal behavior are unchanged.

On success the command prints `{ "status": "ok", "messages": [...], "nextCursor": "...",
"hasMore": true }`. Pass the opaque `nextCursor` back for the same recipient only, after handling
all messages in the page. Omit `--after` to start at the beginning. The page has at most `--limit`
records (1–128, default 128) and at most 1 MiB of compact JSON including the newline. A byte limit
can shorten a page. `hasMore: false` means caught up at that read; reuse the cursor to check for
later arrivals. Acknowledgement, supersession and session removal do not move records in this order.

A gap is `{ "status": "gap", "reason": "..." }`, optionally with the affected `messageId`, and
never advances the cursor. `unindexed` means the recipient has no index; `reset` means the supplied
cursor no longer matches the index. `changed` covers an interrupted write or a detected change to
message directories outside this version of Paj. `missing` and `invalid` report unavailable index
records or inconsistent payloads. `oversized` means the next record will not fit the limits; the
legacy commands can still read it, but this reader cannot continue past it. Invalid argument syntax
and I/O failures exit nonzero.

For the upgrade to paged reads, move all Paj participants together to the new version and point
`PAJ_RUNTIME_DIR` at the same new, empty private directory. Do not mix versions in one runtime.
The feed starts at zero for each fresh registration. Nothing is migrated from the old runtime;
its pending and archived messages stay there. Finish or explicitly reissue outstanding work as
appropriate; a fresh cursor is not evidence that old work was handled.

Paj does not expire archived messages or the index. External removal of retained records, an invalid
index, or an interrupted indexed write can leave a gap; there is no automatic repair, skip, or
backfill. Readers should not treat a gap as caught up. Paj fails closed if it cannot initialize the
index or mark it out of date before a message mutation. The index detects interrupted processes,
not arbitrary filesystem edits or power-loss corruption.

## Reference

- [Agent communication](skills/paj/SKILL.md)
- [Subagent workflow and model overrides](skills/paj-subagents/SKILL.md)
## Companion projects

- [paj-captain](https://github.com/jlodenius/paj-captain) delegates work to main Paj agents and
  tracks assignments.
- [paj-rc](https://github.com/jlodenius/paj-rc) observes and controls live main Pi sessions from a
  private browser.
- [paj.nvim](https://github.com/jlodenius/paj.nvim) sends editor context to Pi for questions,
  explanations, and reviews.
- [paj-voice](https://github.com/jlodenius/paj-voice) adds voice to Pi without requiring Paj, and can
  speak summaries of Paj messages.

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
