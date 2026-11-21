# Model configuration: one writer, a discovered layer, one parse

Status: implemented 2026-11-21.

## Problem

`<agent dir>/models.json` (custom providers, overrides) had readers but no writer. Agents changed it by rewriting
the whole file from Python: 22 sessions did, leaving nine `.bak` copies and a 44 KB file of 40 providers and 370
models, most of them copied from gateways' `/v1/models` and stale from the moment they were written. A bad write
failed validation at read time and the registry silently fell back to the built-in models. The file was parsed twice
per registry build and a model turn built two or three registries. Separately, the fetched catalog cache
(`models/provider-model-catalog.v1.json`, 455 KB) was rewritten on every `304 Not Modified` and refetched on every
daemon start.

## Design

The file format stays JSON with the same schema: existing installs, the TS fork and hand edits keep working.

1. **One writer** (`pa_core::models::store`). Every change is an [`Edit`] applied to the document as a
   `serde_json::Value` (unknown keys survive), then:
   - validated with the reader's own `validate_config` against the composed document (a write the registry would
     reject is refused, with the reader's message);
   - refused when the file has comments (a rewrite would drop them; edit those by hand);
   - written under an exclusive lock on `models.json.lock`, to a temp file renamed over the original, after copying
     the previous version to `models.json.bak` (one backup, overwritten);
   - summarized as a [`Change`] per provider (added, removed, changed models and keys); `dry_run` stops before the
     write.
   Edits: set a provider's fields (creating it), add or replace a model, remove a model or a provider, import a
   document (providers merged by name), split a provider's model list into the discovered layer.
2. **Discovered layer** (`pa_core::models::discovery`). `discover(provider)` reads the provider's `baseUrl`, `api`
   and `apiKey` (resolved like the registry resolves it: `!command`, env var, literal) from `models.json`, lists
   `GET <baseUrl>/models` (OpenAI shape `{"data": [{"id"}]}`; Anthropic `x-api-key` for `anthropic-messages`), and
   writes `<agent dir>/models/discovered/<provider>.json`: `{provider, fetchedAt, source, models}`. A model listed
   before keeps its stored fields; one no longer listed is dropped. A discovered file whose provider is not in
   `models.json` is ignored.
   **Load order:** catalog, then discovered models, then `models.json`: an authored model with the same id wins over
   a discovered one.
3. **Guard.** The built-in rule `pa-models-json-write` refuses a cell that writes `models.json` directly and names
   the command and `rlm.models` functions.
4. **Parse once** (`pa_core::models::document`). The composed document (models.json plus discovered files) is parsed
   and validated once per change of its inputs (path, length and mtime of each file) and shared process-wide; a load
   error is logged once per change instead of only degrading to built-ins. A model turn builds one registry.
5. **Catalog cache.** A `304` moves the snapshot's fetch time in memory and in a small marker beside the cache
   (`<cache>.checked`: url, scope, etag, check time), never by rewriting the 455 KB payload; a fresh process reads the
   marker, so its hourly gate holds. A new payload removes the marker. The supervisor's forced refresh at start stays
   (a conditional request: its `304` now costs a marker write).

## Surfaces

- CLI (`pa-cli`, thin over `store`/`discovery`): `prime-agent model provider <name> [--base-url U] [--api A]
  [--api-key K] [--header K=V]`, `model add <provider>/<id> [--name N] [--context-window N] [--max-tokens N]
  [--reasoning]`, `model remove <provider>[/<id>]`, `model import <file>`, `model discover <provider>`, `model split
  [<provider>...]`; every write takes `--dry-run`.
- Kernel: `rlm.models.list/set_provider/add/remove/import_document/discover/split`, over the host requests
  `models.list/models.set_provider/models.add/models.remove/models.import/models.discover/models.split`
  (`dryRun` on each write). All are in the ready probe and `prompts/layers/core.md`.

## Not done

- No project-level `models.json`.
- Discovery does not probe Ollama's native `/api/tags` or Gemini's model list; `/models` covers OpenAI-compatible
  servers (including Ollama's `/v1`) and Anthropic.
