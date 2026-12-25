# Development

[Back to the README](../README.md)

It is one Cargo workspace. There is no Node.js, Terraform or CDK: the AWS
infrastructure is CloudFormation written by Rust.

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

The tests of the AWS parts are left out unless a
[Moto](https://docs.getmoto.org) server is running.
[The AWS platform](aws.md#testing) says how to run them, and what Moto doesn't
show.

## Without installing

```bash
cargo run -p pipe-cli -- check -C examples/ecad
cargo run -p pipe-cli -- run ecad-ci --local -C examples/ecad --source ecad=../eCad
```

## Made files

| File | Made by |
| ---- | ------- |
| [`pipeline-ir-0.1.schema.json`](../crates/pipeline-ir/pipeline-ir-0.1.schema.json) | `cargo run -p pipeline-ir --example schema`, which prints it |
| [This repository's workflows](../.github/workflows) | `cargo run -p pipe-cli -- compile --target github` |
| [eCad's workflows](../examples/ecad/.github/workflows) | `pipe compile --target github -C examples/ecad` |
| `docs/cover.png` | `docs/cover.svg`, as below |

## The cover

[`cover.png`](cover.png) is part of eCad's publish pipeline and the graph that
`pipe graph` gives for it. To redraw it from [`cover.svg`](cover.svg), with
Chrome:

```bash
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless --window-size=1280,640 --screenshot="$PWD/docs/cover.png" "file://$PWD/docs/cover.svg"
```
