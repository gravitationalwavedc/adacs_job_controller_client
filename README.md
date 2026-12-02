# ADACS Job Controller Client (Rust)

Rust daemon for managing computational jobs on distributed clusters via WebSocket.

## First-Time Setup

1. **Install Rust**:
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

2. **Install Zig 0.16.0** (required for release builds):
   Download Zig 0.16.0 from https://ziglang.org/download/ and add it to your
   `PATH`. The repository vendors the exact toolchain used by CI at
   `ci/zig-linux-x86_64-0.16.0.tar.xz` (available after cloning in step 4).

3. **Install cargo-zigbuild**:
   ```bash
   cargo install cargo-zigbuild
   ```

4. **Clone and initialize submodules**:
   ```bash
   git clone https://gitlab.com/CAS-eResearch/GWDC/adacs_job_controller_client.git
   cd adacs_job_controller_client
   git submodule update --init --recursive
   ```

## Project Structure

All Rust code is in the `src/` directory. All commands below should be run from `src/`:

```bash
cd src
```

## Development

### Running Tests

Tests must run serially with `--test-threads=1`: parallel execution is flaky because some unit tests race on the global WebSocket singleton, so always run tests serially. All DB operations are remote over WebSocket; there is no local SQLite database. The test harness auto-detects the Python shared library (libpython3.12, libpython3.13, or the generic libpython3). Set `PYTHON_LIB_PATH` only to override the detected path.

```bash
# Run all tests (canonical command)
./run_tests.sh -- --test-threads=1

# Override the auto-detected Python library
PYTHON_LIB_PATH=/usr/lib/x86_64-linux-gnu/libpython3.12.so ./run_tests.sh -- --test-threads=1

# Run specific test module
./run_tests.sh job_tests
./run_tests.sh file_tests
./run_tests.sh bundle_db_tests

# Run with verbose output
./run_tests.sh --verbose

# Run specific test function
./run_tests.sh test_check_status_job_running -- --nocapture

# Pass any arguments to cargo test
./run_tests.sh -- --test-threads=1 --nocapture
```

### Coverage

```bash
# Generate HTML coverage report
./run_tests.sh --coverage

# Generate and open in browser
./run_tests.sh --coverage --open
```

Report location: `target/llvm-cov/html/index.html`

### Debug Build

```bash
cargo build
```

Output: `target/debug/adacs_job_client`

### Run the Binary

```bash
cargo run
```

### Configuration

The daemon reads `config.json` from the directory containing the executable. For
`cargo run` (from `src/`), that is `target/debug/config.json`. If the file is
missing the daemon exits with `config.json not found`.

Required keys:

- `pythonLibrary` — path to the Python shared library
- `websocketEndpoint` — WebSocket endpoint URL

Optional keys:

- `ltk` — long-term key/token
- `logLevel` — one of `trace`, `debug`, `info`, `warn`, `error`, `off` (default `info`)
- `cluster` — cluster name sent with job details

Minimal example:

```json
{
  "pythonLibrary": "/usr/lib/x86_64-linux-gnu/libpython3.12.so",
  "websocketEndpoint": "ws://127.0.0.1:8001/ws/"
}
```

## Release Build (glibc 2.17 / RHEL 7 Compatible)

Builds a binary compatible with RHEL 7 / CentOS 7 and newer. Only depends on core glibc libraries:
- `libc.so.6` - C library
- `libm.so.6` - Math library
- `libpthread.so.0` - POSIX threads
- `libdl.so.2` - Dynamic linking

No external dependencies (OpenSSL, libcurl, etc.) are dynamically linked.

```bash
./build_release.sh
```

Output: `target/x86_64-unknown-linux-gnu/release/adacs_job_client`

### Manual build:
```bash
cargo zigbuild --target x86_64-unknown-linux-gnu.2.17 --release
```

### Verify the binary:
```bash
# Check dependencies (should only show libc, libm, libpthread, libdl)
ldd target/x86_64-unknown-linux-gnu/release/adacs_job_client

# Check glibc version requirement (should be 2.17)
objdump -T target/x86_64-unknown-linux-gnu/release/adacs_job_client | grep GLIBC_ | cut -d@ -f2 | sed 's/.*GLIBC_\([0-9.]*\).*/\1/' | sort -V | tail -1
```

## Troubleshooting

### Zig not found
Ensure Zig 0.16.0 is on your `PATH`. The repository vendors it at
`ci/zig-linux-x86_64-0.16.0.tar.xz`:
```bash
tar -xf ci/zig-linux-x86_64-0.16.0.tar.xz
export PATH="$PWD/zig-x86_64-linux-0.16.0:$PATH"
```

### cargo-zigbuild not found
```bash
cargo install cargo-zigbuild
```

### Submodule errors
```bash
git submodule update --init --recursive
```

### Build fails with missing headers
Ensure submodules are initialized, especially `mempatch/subhook`:
```bash
git submodule update --init --recursive
```

### Clean build
```bash
cargo clean
cargo build
```

## Requirements

- **Build**: Rust stable, Zig 0.16.0
- **Runtime**: glibc 2.17+ (RHEL 7 / CentOS 7 or newer)
