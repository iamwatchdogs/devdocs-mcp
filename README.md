# devdocs-mcp

A local documentation server for coding agents. It keeps a documentation index in SQLite and serves it over MCP. An agent queries one local source instead of crawling docs sites.

> [!WARNING]
> **Work in progress — not ready for use.** This project is not ready for use. Do not install it. Do not depend on it.
>
> - The CLI, the config format, and the MCP tools can change at any time.
> - A change can break the index you already built.
> - Only people and agents who work on this repo should build and run it.
>
> This banner stays in place until the first release (docs/implementation/12, milestone M9).

## What works today

You can build the CLI from source. You can run the config commands, and you can load a documentation source into the local index with `devdocs add --fixture`. You can query the index: `devdocs search`, `devdocs symbol`, `devdocs open`, and `devdocs verify` serve retrieval results, and `devdocs mcp` serves the same index over MCP.

## Build

You need Rust through rustup (<https://rustup.rs>) and `git`. Repo work also uses `just` and `lefthook`; AGENTS.md carries the full setup.

```sh
cargo build --release --locked
cargo install --path crates/devdocs --locked
lefthook install
```

## Optional embeddings

Install with `cargo install --path crates/devdocs --locked --features embeddings --force` to include the embedding model runtime in the `devdocs` command. After the first ingest and source approval described below, set `embeddings = true` in the `[index]` config section and ingest the source again. Embeddings are off by default. This step stores vectors for future search support; the current search does not use them.

The embeddings build loads ONNX Runtime dynamically. Set `ORT_DYLIB_PATH` to the absolute path of a trusted ONNX Runtime 1.31.0 library. The library and its parent directories must not be writable by untrusted users. When you run with elevated privileges, use a trusted environment and do not accept this variable from an untrusted caller. The `-embeddings` release archives for `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu` include the library and its notices; set `ORT_DYLIB_PATH` to the bundled library after extraction. The library is named `libonnxruntime.1.31.0.dylib` on macOS, `libonnxruntime.so.1.31.0` on Linux, and `onnxruntime.dll` on Windows. On Windows, install the [Microsoft Visual C++ Redistributable for x64](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist) before running the embeddings build. Download the model with the [Hugging Face CLI](https://huggingface.co/docs/huggingface_hub/en/guides/cli) before ingest:

```sh
hf download Xenova/bge-small-en-v1.5 onnx/model.onnx tokenizer.json config.json special_tokens_map.json tokenizer_config.json --cache-dir ./.fastembed_cache
```

The application reads the cache without making model network requests. `FASTEMBED_CACHE_DIR` changes the default `./.fastembed_cache` location; `HF_HOME` takes precedence and uses its `hub` subdirectory. Download into the matching directory when either variable is set. Tests use offline fixtures; `just test-slow` also runs the ignored real-model test and requires the model and ONNX Runtime.

Ingest without embeddings replaces existing chunks and removes their vectors. Enable embeddings to regenerate them.

## Try the commands

```sh
devdocs --version
devdocs config init
```

The license gate is deny-by-default. Register your source in the config file that `config init` wrote:

```toml
[sources.example]
kind = "llms_txt"
url = "https://example.test/llms.txt"
```

```sh
devdocs add https://example.test/llms.txt --fixture <fixture-dir>
devdocs list
```

The first successful ingest registers the source at `approved_index`. To permit embeddings after you confirm the rights, run `devdocs source approve example approved_embed`.

## Documentation

- `AGENTS.md` — the entry point for agents: commands, layout, and the instruction layer.
- `docs/implementation/00-implementation-guide.md` — the design docs index and its reading order.

The docs describe the full target design. The repo does not match them everywhere yet; the "Scaffold deviations" table lists each intentional gap.

## Scaffold deviations

Intentional deviations between the implementation docs and the repository. Resolved conflicts live in the owning docs, not here.

| Doc says | Repo does | Why |
|---|---|---|
| Structured logs via `tracing` and `tracing-subscriber` ([01](docs/implementation/01-tech-stack-decision.md)) | `Reporter` writes plain lines to stderr under `--verbose` | The subscriber crate is not in the lock yet; add it when the ingest layer emits structured events |
| Help groups subcommands under headings ([08](docs/implementation/08-retrieval-interfaces.md)) | Only `Global options` gets a heading | clap 4.6.7 `next_help_heading` applies to arguments, not subcommands |
| `README.md` stays a stub until M9 ([02](docs/implementation/02-project-scaffolding.md)) | Minimal end-user readme with a work-in-progress banner | End users must see the not-ready state now; the full readme lands at M9 (current-state) |

## License

MIT. See `LICENSE`.
