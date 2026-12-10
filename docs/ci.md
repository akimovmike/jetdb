# CI Tools

CI tools and execution methods used in the jetdb project.

## Tool List

### 1. cargo test — Run Tests

Run all unit tests and integration tests across the project.

```bash
cargo test
```

Per-crate tests:

```bash
cargo test -p jetdb          # Library only
cargo test -p jetdb-cli      # CLI only
```

Some test data is not stored in the repository. Run `scripts/fetch-testdata.sh` once to download it; tests that need it are skipped while it is absent. CI runs the script before `cargo test`. See `testdata/SOURCES.md`.

The write module of the library is behind the `write` feature, which a plain `cargo test` does not build; the CLI has a `write` feature of its own that turns on the library's and adds the `edit` subcommand. It is tested, linted and documented a second time with the feature on, and `scripts/quality-check.sh` and CI both do so:

```bash
cargo test -p jetdb --features write
cargo test -p jetdb-cli --features write
```

### 2. cargo clippy — Linting

Rust static analysis tool. Treats warnings as errors to maintain code quality.

```bash
cargo clippy --all-targets -- -D warnings
cargo clippy -p jetdb --all-targets --features write -- -D warnings
cargo clippy -p jetdb-cli --all-targets --features write -- -D warnings
```

Installation (if not already included with rustup):

```bash
rustup component add clippy
```

### 3. Wasm — WASI, Browser, and npm Package Tests

The library is also tested on WebAssembly, on two targets. They are separate builds, and dependencies can compile different code on each (`cfb` → `web-time` uses JavaScript only on the browser target), so passing on one does not cover the other.

- WASI (`wasm32-wasip1`): the whole library test suite runs under wasmtime, where it can open the files under `testdata/`
- Browser (`wasm32-unknown-unknown`): this target has no filesystem, so `crates/jetdb/tests/wasm_browser.rs` embeds its databases, opens them from memory through `PageReader::open_reader`, and runs on Node.js. Building these tests also builds the library for the browser
- npm package (`crates/jetdb-wasm`): `scripts/build-wasm-package.sh` builds the `jetdb-wasm` package into `crates/jetdb-wasm/pkg/`, and `scripts/test-wasm-package.sh` installs it with npm into a temporary directory and runs `crates/jetdb-wasm/tests/smoke.mjs` on its Node.js build and its web build, and checks that it has the README npm shows on its page. It then type-checks `crates/jetdb-wasm/tests/types/check.ts` against the same install with TypeScript, pinned by the `package-lock.json` next to it, once as Node.js resolves the package and once as a bundler does

Run from the repository root. The browser tests embed `testdata/V1997/nwind.mdb`, which is not stored in the repository, so fetch the test data first:

```bash
scripts/fetch-testdata.sh
CARGO_TARGET_WASM32_WASIP1_RUNNER="wasmtime run --dir $(pwd)" cargo test --target wasm32-wasip1 -p jetdb
CARGO_TARGET_WASM32_WASIP1_RUNNER="wasmtime run --dir $(pwd)" cargo test --target wasm32-wasip1 -p jetdb --features write
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner cargo test --target wasm32-unknown-unknown -p jetdb --test wasm_browser
cargo build --target wasm32-unknown-unknown -p jetdb --features write
scripts/build-wasm-package.sh
scripts/test-wasm-package.sh
```

The second WASI run and the second browser-target build have the `write` feature on, so the write module is compiled and tested for both targets too.

On WASI, tests build test-data paths from the absolute path of the repository, so wasmtime is given that same directory. `std::env::temp_dir()` is not available on WASI and panics there; a test that needs a scratch file on disk writes it under `target/tmp/` instead.

Installation:

```bash
rustup target add wasm32-unknown-unknown wasm32-wasip1
cargo install wasm-bindgen-cli --version <version> --locked
```

`wasm-bindgen-test-runner` and `wasm-bindgen` (both installed by `wasm-bindgen-cli`) must be the same version as `wasm-bindgen` in `Cargo.lock`; `scripts/build-wasm-package.sh` stops if `wasm-bindgen` differs. Find that version with:

```bash
cargo metadata --format-version 1 --filter-platform wasm32-unknown-unknown | jq -r '.packages[] | select(.name == "wasm-bindgen") | .version'
```

The browser tests also need Node.js, and the package build and test need jq and npm. For wasmtime, see https://wasmtime.dev/ (on macOS, `brew install wasmtime`).

The Wasm package job in CI also runs `scripts/test-wasm-browser.sh`, which drives the developer page `crates/jetdb-wasm/examples/index.html` with Playwright in Chromium, Firefox and WebKit. The page opens a file and calls any method of `Database` on it; the tests check that it lists every method and call each with the test data. `scripts/quality-check.sh` does not run it. To run it locally, build the package and install the browsers for the Playwright version pinned by `crates/jetdb-wasm/tests/browser/package-lock.json` first:

```bash
npm ci --prefix crates/jetdb-wasm/tests/browser
(cd crates/jetdb-wasm/tests/browser && npx playwright install)
scripts/test-wasm-browser.sh
```

### 4. cargo audit — Vulnerability Check

Check dependency crates for known security vulnerabilities.

```bash
cargo audit
```

Installation:

```bash
cargo install cargo-audit
```

### 5. cargo doc — Documentation Build

Generate API documentation for the entire workspace. Detects broken links and doc comment syntax errors. Warnings fail it, such as public documentation linking to a private item.

```bash
RUSTDOCFLAGS="-D warnings" cargo doc --workspace
RUSTDOCFLAGS="-D warnings" cargo doc -p jetdb --features write
```

Generated documentation is output to `target/doc/jetdb/index.html`.

### 6. rust-code-analysis-cli — Complexity Metrics

Measure cyclomatic complexity, cognitive complexity, and other source code metrics.

```bash
rust-code-analysis-cli -m -p crates/ -X '**/node_modules/**' 'crates/jetdb-wasm/pkg/**' -O json
```

The raw JSON output is piped through the `complexity-filter` crate (`crates/complexity-filter/`) to display only functions exceeding the threshold (CC>=10, Cognitive>=10, or SLOC>=50). The `quality-check.sh` script runs this automatically. The `-X` patterns leave out third-party and generated code: the npm packages installed for the browser tests (`node_modules`) and the `jetdb-wasm` package generated by wasm-bindgen (`crates/jetdb-wasm/pkg/`).

Installation:

```bash
cargo install rust-code-analysis-cli --locked
```

> **Note**: The `--locked` flag is required. Without it, compilation fails due to a tree-sitter version mismatch ([GitHub Issue #1140](https://github.com/nickel-org/rust-code-analysis/issues/1140)).
>
> This project's last release was January 2023 and maintenance has stalled.

### 7. cargo-llvm-cov — Test Coverage

Measure test coverage using LLVM source-based code coverage.

```bash
cargo llvm-cov --workspace --ignore-filename-regex 'jetdb-wasm/src/js\.rs'
```

HTML report:

```bash
cargo llvm-cov --workspace --html --ignore-filename-regex 'jetdb-wasm/src/js\.rs'
```

The HTML report is output to `target/llvm-cov/html/index.html`.

Installation:

```bash
cargo install cargo-llvm-cov
```

> **Note**: The `llvm-tools-preview` component is required. It will be installed automatically on first run.

CI measures the same in its Coverage job, after fetching the test data, and shows the table of files in the summary of the run. For a pull request from this repository, it also puts the table in a comment on the pull request, which each push updates.

#### Coverage Notes

`jetdb-wasm/src/js.rs`, which turns the values of the library into JavaScript values, is left out: the JavaScript tests of the package (`scripts/test-wasm-package.sh` and `scripts/test-wasm-browser.sh`) exercise it, and llvm-cov counts only what the Rust tests run.

Most uncovered lines are error paths that valid database files do not reach: error-mapping closures (`.map_err`), `.ok_or()` error paths for missing columns, XML parse error branches, and `continue` branches for malformed data. llvm-cov counts each closure as a separate function, which makes the function coverage look lower than the line coverage. The coverage of each file is in the table of the Coverage job of CI.

### 8. Golden master — Read Path Unchanged

`scripts/golden-0j.sh` runs every read-only CLI command over every database under `testdata/` and records stdout, stderr and exit status. `scripts/golden-0j.sh --check` compares such a capture with the committed manifest `scripts/golden-0j.sha256`, so a change in the read behavior of the library fails it. The CLI is built twice, without and with the `write` feature of the library, and each build is captured and checked, so adding write support cannot change what the CLI reads. The test data is fetched first.

```bash
scripts/fetch-testdata.sh
cargo build --release -p jetdb-cli
bash scripts/golden-0j.sh target/release/jetdb target/golden-0j-default
bash scripts/golden-0j.sh --check target/golden-0j-default
cargo build --release -p jetdb-cli --features write
bash scripts/golden-0j.sh target/release/jetdb target/golden-0j-write
bash scripts/golden-0j.sh --check target/golden-0j-write
```

CI runs it in its own Golden master job.

## Quality Check Script

`scripts/quality-check.sh` runs all checks in sequence with pass/fail reporting. Always use this script instead of running checks manually.

```bash
scripts/quality-check.sh
```

The script stops immediately on test or clippy failure. Other checks (wasm, audit, doc, coverage, complexity, golden) report failures but continue to run. The wasm, audit, coverage and complexity checks are skipped when their tools are not installed.

## Execution Order

The quality check script runs checks in the following order:

1. `cargo test`, then `cargo test -p jetdb --features write` and `cargo test -p jetdb-cli --features write` — Verify existing tests pass first
2. `cargo clippy --all-targets -- -D warnings`, then the same for `jetdb` and `jetdb-cli` with `--features write` — Check code quality
3. Wasm — Run the library tests on WASI (also with `--features write`) and the browser tests on Node.js, build the library for the browser with `--features write`, and build and test the npm package
4. `cargo audit` — Check for security issues
5. `cargo doc --workspace`, then `cargo doc -p jetdb --features write` — Verify documentation builds correctly, without warnings
6. `cargo llvm-cov --workspace` — Measure test coverage, without `jetdb-wasm/src/js.rs`
7. `rust-code-analysis-cli` — Measure code complexity
8. Golden master — Check that the CLI read output is unchanged, built without and with the CLI's `write` feature

Tests and clippy are fatal — the script aborts if either fails. Coverage and complexity run last because they take the longest.
