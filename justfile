set positional-arguments

# Run unit and integration tests.
test: unit integration

# Run Rust unit tests.
unit *args:
    cargo test "$@"

# Run CLI integration tests.
integration *args:
    bats "$@" tests/integration.bats
