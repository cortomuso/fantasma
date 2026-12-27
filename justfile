set dotenv-load := false

export DATABASE_URL := `scripts/dev-postgres.sh url`
export DATABASE_CERT := `scripts/dev-postgres.sh cert`

default: lint test

pg:
    @scripts/dev-postgres.sh start >/dev/null
    @sqlx migrate run --source crates/store/migrations >/dev/null

pg-stop:
    scripts/dev-postgres.sh stop

lint: pg
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo sqlx prepare --workspace --check -- --all-targets --locked
    typos
    tofu -chdir=deploy/tofu fmt -check
    tofu -chdir=deploy/tofu init -backend=false -input=false -lockfile=readonly >/dev/null
    tofu -chdir=deploy/tofu validate
    tofu -chdir=deploy/tofu test
    git ls-files -z '*.sh' | xargs -0 shellcheck --severity warning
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

run *args: pg
    FANTASMA_DATABASE_URL=$DATABASE_URL FANTASMA_KEY_ENCRYPTION_KEY=$(scripts/dev-postgres.sh kek) cargo run -p fantasma -- {{args}}

ci: lint test coverage audit secrets workflows

bench: pg
    cargo bench --workspace

# Scores a matchday of that many leagues with one instance while others read, and says how fast.
drain leagues="10000" scored="19" workers="4": pg
    DRAIN_LEAGUES={{leagues}} DRAIN_SCORED={{scored}} DRAIN_WORKERS={{workers}} cargo test --release --locked -p fantasma-api --test drain -- --ignored --nocapture

# Refresh .sqlx/ after changing a query! so offline builds (image, benches) keep compiling.
prepare: pg
    cargo sqlx prepare --workspace -- --all-targets --locked

openapi:
    cargo run -q -p fantasma -- openapi > api/openapi.json
    cargo run -q -p fantasma-api --example league_schema > api/league-v1.schema.json

# Generate the SDKs from api/openapi.json.
sdk:
    nix develop .#sdk --command sdk/generate.sh

sdk-test:
    nix develop .#sdk --command sdk/swift/test/run.sh
    nix develop .#sdk --command sdk/typescript/test/run.sh
    nix develop .#sdk --command sdk/kotlin/test/run.sh

smoke:
    scripts/smoke.sh

# A headless Chrome signs in to example/ and submits a lineup, against the image. `just example serve` leaves it all running to try by hand.
example mode="browse":
    nix develop .#example --command example/test/run.sh {{mode}}

# Builds the documentation in target/docs and checks its links. `just docs run` runs the commands of its pages against the image.
docs mode="build":
    docs/{{mode}}.sh

# `settings` prints what the settings note needs from UpCloud, with a password. `just infra staging destroy` deletes staging.
# Creates the server, the database and the load balancer on UpCloud, or changes them. It shows the plan and asks first.
infra env action="apply":
    @scripts/infra.sh {{env}} {{action}}

# Sets up the server of prod or staging, or brings it up to date. Send it the settings on stdin.
host env:
    @scripts/host.sh {{env}}

# Puts a released version on the server, one copy at a time. `--no-migrate` goes back to an older version.
deploy env version *flags:
    @scripts/deploy.sh {{env}} {{version}} {{flags}}

# Sets up a virtual Debian server, deploys to it under load and breaks it in the ways that docs/src/operate.md describes.
deploy-test:
    nix develop .#deploy --command deploy/test/run.sh

# Opens the release pull request: next version and changelog. Merging it publishes the image.
release:
    test "$(git rev-parse HEAD)" = "$(git ls-remote origin refs/heads/main | cut -f1)"
    GIT_TOKEN=$(gh auth token) release-plz release-pr
