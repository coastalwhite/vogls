lint:
	cargo clippy --workspace

format:
	cargo fmt --check

format-fix:
	cargo fmt

check:
    RUSTFLAGS="-D warnings" cargo check --workspace

precommit: check lint format

test-bytecode *FLAGS:
    {{quote(just_executable())}} --justfile {{quote(justfile())}} test -B

test-cranelift *FLAGS:
    {{quote(just_executable())}} --justfile {{quote(justfile())}} test --cranelift

test *FLAGS:
    cargo build --bin vogls-test --profile=fast-dev
    ./target/fast-dev/vogls-test unit {{FLAGS}}

cargo-test:
    cargo test --workspace

# Expects the Python environment of `nix develop .#testing`.
python-test *FLAGS:
    python -m pytest {{quote(justfile_directory())}}/crates/vogls-python/tests {{FLAGS}}

integration-test-setup:
    git submodule update --init
    {{quote(just_executable())}} -f tests/bench/prime/Justfile build

integration-test *FLAGS:
    cargo build --bin vogls-test --profile=release
    ./target/release/vogls-test integration {{FLAGS}}

coverage:
    cargo llvm-cov clean --workspace
    # cargo llvm-cov --no-report test
    cargo llvm-cov --no-report run --bin vogls-test -- --skip aes
    cargo llvm-cov report --html

build-site: build-site-pipeline-explorer build-site-python-docs build-site-docs

build-site-docs:
    rm -rf site/docs
    cd docs && mdbook build --dest-dir ../site/docs
    {{quote(just_executable())}} {{quote(justfile_directory())}}/tools/pipeline-explorer/build-site
    cp -r {{quote(justfile_directory())}}/tools/pipeline-explorer/webapp/dist site/pipeline-explorer

build-site-python-docs:
    rm -rf site/py-docs
    uv run pdoc vogls --math -n --output-directory site/py-docs

build-site-pipeline-explorer:
    rm -rf site/pipeline-explorer
    {{quote(just_executable())}} {{quote(justfile_directory())}}/tools/pipeline-explorer/build-site
    cp -r {{quote(justfile_directory())}}/tools/pipeline-explorer/webapp/dist site/pipeline-explorer

build-dist-wheel:
    maturin build --profile dist --config .cargo/dist.toml --manifest-path crates/vogls-python/Cargo.toml --features tailcall

build-dist-cli:
    cargo build --bin vogls --profile dist --config .cargo/dist.toml --features tailcall

deps: deps-git deps-rs deps-py

deps-git:
	git --version
	git submodule update --init

deps-rs:
	rustup --version
	rustup target add wasm32-unknown-unknown
	cargo --version
	cargo install wasm-bindgen-cli --version 0.2.114
	cargo install mdbook
	cargo install cargo-llvm-cov

deps-py:
	uv --version
	uv venv --allow-existing
	uv pip install pdoc
	uv pip install -e {{quote(justfile_directory())}}/crates/vogls-python

