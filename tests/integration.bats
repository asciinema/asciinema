#!/usr/bin/env bats

setup_file() {
    bats_require_minimum_version 1.7.0

    export ASCIINEMA_BIN="$BATS_TEST_DIRNAME/../target/integration-test/asciinema"
    export ASCIINEMA_GEN_DIR="$BATS_FILE_TMPDIR/generated"
    export FIXTURES="$BATS_TEST_DIRNAME/casts"

    cd "$BATS_TEST_DIRNAME/.." || return
    cargo build --profile=integration-test --locked
}

setup() {
    STREAM_PID=""

    export ASCIINEMA_CONFIG_HOME="$BATS_TEST_TMPDIR/config"
    export ASCIINEMA_STATE_HOME="$BATS_TEST_TMPDIR/state"
    export ASCIINEMA_SERVER_URL=https://asciinema.example.com

    mkdir -p "$ASCIINEMA_CONFIG_HOME" "$ASCIINEMA_STATE_HOME"
    printf "[notifications]\nenabled = false\n" > "$ASCIINEMA_CONFIG_HOME/config.toml"
    cd "$BATS_TEST_TMPDIR" || return
}

teardown() {
    stop_stream

    if [[ -f "$BATS_TEST_TMPDIR/stream.log" ]]; then
        cat "$BATS_TEST_TMPDIR/stream.log"
    fi
}

stop_stream() {
    if [[ -n "${STREAM_PID:-}" ]]; then
        kill "$STREAM_PID" 2>/dev/null || true
        wait "$STREAM_PID" 2>/dev/null || true
        STREAM_PID=""
    fi
}

wait_for_player() {
    local attempt

    for ((attempt = 0; attempt < 50; attempt++)); do
        if curl -fsS --connect-timeout 1 --max-time 1 \
            http://127.0.0.1:8081 > "$BATS_TEST_TMPDIR/player.html"; then
            return 0
        fi

        kill -0 "$STREAM_PID"
        sleep 0.1
    done

    printf "Streaming server did not become ready\n" >&2

    return 1
}

require_terminal() {
    if ! ( : <> /dev/tty ) 2>/dev/null; then
        skip "controlling terminal is not available"
    fi
}

@test "help: short flag" {
    run -0 "$ASCIINEMA_BIN" -h
    [[ "$output" == *"Terminal session recorder"* ]]
    [[ "$output" == *"Commands:"* ]]
}

@test "help: long flag" {
    run -0 "$ASCIINEMA_BIN" --help
    [[ "$output" == *"Terminal session recorder"* ]]
}

@test "help: subcommand" {
    run -0 "$ASCIINEMA_BIN" help
    [[ "$output" == *"Terminal session recorder"* ]]
}

@test "version: short flag" {
    run -0 "$ASCIINEMA_BIN" -V
    [[ "$output" == *"asciinema"* ]]
}

@test "version: long flag" {
    run -0 "$ASCIINEMA_BIN" --version
    [[ "$output" == *"asciinema"* ]]
}

@test "auth: prints authorization URL" {
    run -0 "$ASCIINEMA_BIN" auth
    [[ "$output" == *"Open the following URL in a web browser"* ]]
}

@test "record: captures output" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "hello world"' --return record.cast
    grep -Fq '"o",' record.cast
    grep -Fq 'hello world' record.cast
}

@test "record: asciicast v2 format" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "test v2"' \
        --output-format asciicast-v2 --return record.cast

    [ -s record.cast ]
}

@test "record: asciicast v3 format" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "test v3"' \
        --output-format asciicast-v3 --return record.cast

    [ -s record.cast ]
}

@test "record: raw format" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "test raw"' \
        --output-format raw --return record.raw

    [ -s record.raw ]
}

@test "record: txt format" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "test txt"' \
        --output-format txt --return record.txt

    [ -s record.txt ]
}

@test "record: --return propagates the child exit status" {
    run -42 "$ASCIINEMA_BIN" record --headless --command 'exit 42' --return record.cast
    [ -s record.cast ]
}

@test "record: append preserves both recordings" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "first"' --return record.cast
    "$ASCIINEMA_BIN" record --headless --command 'echo "second"' --append --return record.cast
    grep -Fq 'first' record.cast
    grep -Fq 'second' record.cast
}

@test "record: accepts an idle time limit" {
    "$ASCIINEMA_BIN" record --headless --command 'echo start; sleep 2; echo end' \
        --idle-time-limit 1 --return record.cast

    [ -s record.cast ]
}

@test "play: reads a recording from a file" {
    require_terminal

    local fixture="$FIXTURES/minimal-v2.cast"
    run -0 timeout --foreground 10s "$ASCIINEMA_BIN" play --speed 1000 "$fixture"
    [[ "$output" == *"Replaying session from $fixture"* ]]
    [[ "$output" == *"Playback ended"* ]]
}

@test "play: reads a recording from stdin" {
    require_terminal

    run -0 timeout --foreground 10s "$ASCIINEMA_BIN" play --speed 1000 - \
        < "$FIXTURES/minimal-v2.cast"

    [[ "$output" == *"Replaying session from -"* ]]
    [[ "$output" == *"Playback ended"* ]]
}

@test "stream: serves the player over HTTP" {
    timeout --kill-after=1s 10s "$ASCIINEMA_BIN" stream --headless \
        --local 127.0.0.1:8081 --command 'echo streaming test; sleep 30' --return \
        > "$BATS_TEST_TMPDIR/stream.log" 2>&1 3>&- &

    STREAM_PID=$!

    wait_for_player
    grep -Fq 'AsciinemaPlayer' "$BATS_TEST_TMPDIR/player.html"
}

@test "session: captures output" {
    "$ASCIINEMA_BIN" session --headless --output-file session.cast \
        --command 'echo "session test"' --return

    grep -Fq 'session test' session.cast
}

@test "session: --return propagates the child exit status" {
    run -13 "$ASCIINEMA_BIN" session --headless --output-file session.cast \
        --command 'exit 13' --return

    grep -Fq '"x", "13"' session.cast
}

@test "session: records while serving the player over HTTP" {
    timeout --kill-after=1s 10s "$ASCIINEMA_BIN" session --headless \
        --output-file session.cast --stream-local 127.0.0.1:8081 \
        --command 'echo stream session; sleep 30' --return \
        > "$BATS_TEST_TMPDIR/stream.log" 2>&1 3>&- &

    STREAM_PID=$!

    wait_for_player
    grep -Fq 'AsciinemaPlayer' "$BATS_TEST_TMPDIR/player.html"
    stop_stream
    grep -Fq 'stream session' session.cast
}

@test "session: asciicast v2 format" {
    "$ASCIINEMA_BIN" session --headless --output-file session.cast \
        --output-format asciicast-v2 --command 'echo "session v2"' --return

    grep -Fq 'session v2' session.cast
}

@test "session: append preserves both recordings" {
    "$ASCIINEMA_BIN" session --headless --output-file session.cast \
        --command 'echo "first session"' --return

    "$ASCIINEMA_BIN" session --headless --output-file session.cast \
        --append --command 'echo "second session"' --return

    grep -Fq 'first session' session.cast
    grep -Fq 'second session' session.cast
}

@test "cat: concatenates recordings to stdout" {
    "$ASCIINEMA_BIN" record --headless --command 'echo "first recording"' --return first.cast
    "$ASCIINEMA_BIN" record --headless --command 'echo "second recording"' --return second.cast

    run -0 "$ASCIINEMA_BIN" cat first.cast second.cast
    [[ "$output" == *"first recording"* ]]
    [[ "$output" == *"second recording"* ]]
}

@test "cat: accepts mixed asciicast versions" {
    run -0 "$ASCIINEMA_BIN" cat "$FIXTURES/minimal-v2.cast" "$FIXTURES/minimal-v3.cast"
    [[ "$output" == *'"version":'* ]]
}

@test "convert: asciicast v1 to v3" {
    "$ASCIINEMA_BIN" convert "$FIXTURES/minimal-v1.json" converted.cast
    grep -Fq '"version":3' converted.cast
}

@test "convert: asciicast v2 to v3" {
    "$ASCIINEMA_BIN" convert "$FIXTURES/minimal-v2.cast" converted.cast
    grep -Fq '"version":3' converted.cast
}

@test "convert: raw format" {
    "$ASCIINEMA_BIN" convert --output-format raw "$FIXTURES/minimal-v2.cast" converted.raw
    [ -f converted.raw ]
}

@test "convert: txt format" {
    "$ASCIINEMA_BIN" convert --output-format txt "$FIXTURES/minimal-v2.cast" converted.txt
    [ -f converted.txt ]
}

@test "convert: writes to stdout" {
    run -0 "$ASCIINEMA_BIN" convert "$FIXTURES/minimal-v2.cast" -
    [[ "$output" == *'"version":3'* ]]
}

@test "convert: overwrites an existing file when requested" {
    printf "existing content\n" > converted.cast

    "$ASCIINEMA_BIN" convert --overwrite "$FIXTURES/minimal-v2.cast" converted.cast
    grep -Fq '"version":3' converted.cast
}
