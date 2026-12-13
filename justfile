set dotenv-load := false

export DATABASE_URL := `scripts/dev-postgres.sh url`

default: lint test

pg:
    @scripts/dev-postgres.sh start >/dev/null

pg-stop:
    scripts/dev-postgres.sh stop

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    typos
    ! git grep -nIE '\b(TODO|FIXME|XXX)\b' -- ':!justfile' ':!.github'

test: pg
    cargo nextest run --workspace --locked
    cargo test --workspace --doc --locked

coverage min="90": pg
    cargo llvm-cov nextest --workspace --exclude fantasma --locked --fail-under-lines {{min}}

audit:
    cargo deny --locked check
    cargo machete

secrets:
    gitleaks git --redact

workflows:
    actionlint
    zizmor .github/workflows

# Build the CodSpeed benchmarks; measure them with `codspeed run -m <mode> -- just bench <mode>`.
bench-build mode="simulation":
    cargo codspeed build -m {{mode}} --workspace --locked

bench mode="simulation":
    cargo codspeed run -m {{mode}} --workspace

run *args: pg
    FANTASMA_DATABASE_URL=$DATABASE_URL cargo run -p fantasma -- {{args}}

ci: lint test coverage audit secrets workflows
