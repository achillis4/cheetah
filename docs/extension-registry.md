# Cheetah's extension registry

Extensions that use Cheetah's API (web views, panels, custom editors, walkthroughs) can't be
published to Zed's registry. A Cheetah registry is a JSON file that lists their releases.

## Cheetah's registry

Cheetah reads https://github.com/achillis4/cheetah-extensions by default. To add an extension,
open a pull request against its `index.json`.

## Using another one

```json
{ "extension_registry_url": "https://raw.githubusercontent.com/OWNER/REPOSITORY/main/index.json" }
```

Its extensions appear at the top of the Extensions page, and installed ones are updated when
that page is opened, as `extension_auto_update` and `auto_update_extensions` allow.

## The index

```json
{
  "extensions": [
    {
      "id": "my-extension",
      "name": "My Extension",
      "version": "0.1.0",
      "description": "What it does.",
      "url": "https://github.com/OWNER/my-extension/releases/download/v0.1.0/my-extension.tar.gz"
    }
  ]
}
```

`url` may be relative to the index. It must be an `https` address.

## Publishing

1. Package the extension with the extension CLI (`crates/extension_cli`), which writes
   `archive.tar.gz`.
2. Attach the archive to a release of the extension's repository.
3. Add or change its entry in the index, with the same `id` and `version` as the manifest.
