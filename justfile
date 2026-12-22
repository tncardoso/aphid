# Format, lint and test before a commit.
#
# Four jobs and not one per CPU: gpui and gpui-component take some GB of
# memory each to check, and sixteen compilers at once can fill the RAM.
pre-commit:
    cargo fmt
    cargo clippy --workspace --all-targets -j 2 -- -D warnings
    cargo test -j 2

build:
    cargo build -j 4

# One binary holds both: the alate is the `aphid alate` subcommand. Extra
# arguments go to cargo, as in `just install --features telegram,voice`.
#
# Install aphid and alate into ~/.cargo/bin
install *ARGS:
    cargo install --path crates/aphid-cli --locked -j 4 {{ARGS}}

# Build vhs gifs for the landing page
gifs: gif-aphid gif-alate gif-colony

gif-aphid: (_gif "aphid")

gif-alate: (_gif "alate")

gif-colony: (_gif "colony")

_gif name:
    cd site/assets && vhs {{name}}.tape

# Build the full site: the book first, then Hugo.
#
# The order matters. mdbook renders into site/static/docs/, and Hugo copies
# that tree into site/public/docs/ as it builds. Run Hugo first and the docs
# are missing or stale.
site *ARGS:
    mdbook build
    # --cleanDestinationDir because mdbook fingerprints its stylesheets
    # (aphid-<hash>.css). Without it, every edit leaves the previous hash
    # behind in site/public/ to be deployed as dead weight.
    cd site && hugo --minify --cleanDestinationDir {{ARGS}}

# The same site, served on this machine.
serve:
    mdbook build
    cd site && hugo server
