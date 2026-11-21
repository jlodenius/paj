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

Set `PAJ_PROJECT_DIRS` to comma-separated project search roots; the default is `~/Development`.
