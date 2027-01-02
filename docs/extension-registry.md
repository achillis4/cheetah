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

With the extension in its own GitHub repository, named by `repository` in `extension.toml`:

```sh
script/cheetah-extension publish ../my-extension --dry-run  # shows what would happen
script/cheetah-extension publish ../my-extension
```

It packages the extension, makes a release `v<version>` with the archive, and opens a pull
request that lists it in the registry (`--registry owner/repository` for another one). It needs
the GitHub CLI, signed in.

By hand: attach the archive from `script/cheetah-extension package` to a release, then add or
change the entry in the index, with the same `id` and `version` as the manifest.

See [cheetah-extension-api.md](cheetah-extension-api.md) for writing one.
