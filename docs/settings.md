# Settings

[Back to setup](../README.md).

## Model defaults

Subagents inherit the parent model by default. To route by model family, add `subagents` to
[`paj.json`](../README.md#shared-settings):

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

## Project search roots

Set `projects.roots` in [`paj.json`](../README.md#shared-settings) to resolve projects by name:

```json
{
  "projects": {
    "roots": ["~/src/**", "/srv/projects/*", "~/dotfiles"]
  }
}
```

Patterns use the same syntax as Captain's workspace allowlist: an absolute or `~/` path,
`*` within one path component, and `**` for zero or more directory levels. A plain path matches
only that directory. If roots are omitted or empty, name lookup is disabled; absolute project
paths still work.
