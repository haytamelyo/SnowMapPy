# Contributing

Thank you for your interest in contributing to SnowMapPy!

---

## Ways to Contribute

We welcome contributions of all kinds:

- **Bug Reports**: report a problem on the [issue tracker](https://github.com/haytamelyo/SnowMapPy/issues)
- **Feature Requests**: propose an idea
- **Documentation**: improve these pages
- **Code**: fix bugs or add features
- **Testing**: try new features on your own regions and report what you find

---

## Getting Started

SnowMapPy is a Python package built on a compiled core written in Rust. The gap-filling runs in the core, and the Python package (`python/SnowMapPy`) keeps the public API and the `snowmappy` command. To work on it, you need:

- Python 3.11 or newer
- a stable Rust toolchain, installed with [rustup](https://rustup.rs)

### 1. Fork the Repository

Click the "Fork" button on [GitHub](https://github.com/haytamelyo/SnowMapPy).

### 2. Clone Your Fork

```bash
git clone https://github.com/YOUR_USERNAME/SnowMapPy.git
cd SnowMapPy
```

### 3. Set Up Development Environment

```bash
# Create and activate a virtual environment
python -m venv .venv
source .venv/bin/activate   # Linux/macOS
.venv\Scripts\activate      # Windows

# Build the compiled core and install the package into this environment
# (psutil and pillow are for the checks in bench/)
pip install maturin psutil pillow
maturin develop --release

# Check
snowmappy --version
```

Changes to the Python files in `python/SnowMapPy/` take effect straight away. After you change anything under `crates/`, run `maturin develop --release` again.

!!! tip
    `pip install .` also builds the package from a source checkout, and needs Rust as well. Use `maturin develop --release` while you develop.

### 4. Create a Branch

```bash
git checkout -b feature/your-feature-name
# or
git checkout -b fix/issue-description
```

---

## Development Workflow

### The Rule: Output Values Do Not Change

SnowMapPy 1.0.0 writes output values that are **bit for bit identical to SnowMapPy 0.0.1**, the version described in the paper. This covers the same float16 numbers, missing pixels (NaN) in the same places, and the same pixel counters, for every combination of interpolation method and spatial correction. Every change must keep it that way.

You must run the parity checks below after any change to the core (`crates/snowmappy-core`) or to the code that writes the output. Both checks must pass:

- `python bench/compare_outputs.py GOLDEN NEW` compares the values of a new output with a golden output made by 0.0.1.
- `python bench/check_metadata.py NEW.zarr` checks the attributes and layout of a new store.

!!! danger "Never edit or loosen the checks"
    Do not change `bench/compare_outputs.py` or `bench/check_metadata.py` to make a change pass. Do not edit golden outputs, and never make them with the new code: only SnowMapPy 0.0.1 makes them. If a check fails, the change is wrong.

### Code Style

- **Python**: follow the style of the file you change. The public names, signatures, defaults and return types of 0.0.1 must stay as they are: `process_modis_ndsi_cloud`, `modis_time_series_cloud`, and every name exported by `SnowMapPy`, `SnowMapPy.core` and `SnowMapPy.cloud`.
- **Rust, in code that computes values**: use float64 for every intermediate value and cast to the output type only when writing. Do not use fused multiply-add (`mul_add`) or fast-math. Compute the sums of the spatial correction (mean snow elevation, gap ratio) as serial row-major sums, never as parallel reductions. Write the interpolation formulas term by term, as in `python/SnowMapPy/_numba_kernels.py`. If any of these rules is broken, the output bits can change.

### Running Tests

**Rust tests:**

```bash
cargo test -p snowmappy-core -p snowmappy-ee -p snowmappy-jobs -p snowmappy-mcp
```

**Parity with SnowMapPy 0.0.1** (required after any change to the core or the writer):

1. Install SnowMapPy 0.0.1 in its own virtual environment. Never install it next to the development package.

    ```bash
    python -m venv .venv-ref
    .venv-ref/bin/pip install -c bench/reference-constraints.txt SnowMapPy==0.0.1 psutil
    # Windows: .venv-ref\Scripts\pip install -c bench/reference-constraints.txt SnowMapPy==0.0.1 psutil
    ```

    `bench/reference-constraints.txt` pins the dependency versions that 0.0.1 is checked with. Without it, a fresh install pulls xee 0.1, which 0.0.1's loader cannot use.

2. Make test inputs and golden outputs with 0.0.1:

    ```bash
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name NAME
    # Windows: .venv-ref\Scripts\python bench/make_fixtures.py synthetic --name NAME
    ```

    The `synthetic` mode makes realistic MODIS-like inputs without Earth Engine. The inputs go to `bench/fixtures/NAME/`, and the golden outputs of the 9 option combinations go to `bench/golden/NAME/<method>_<spatial>/`. The `gee` mode (`--project`, `--shapefile`, `--start`, `--end`) downloads a real region instead, and needs an Earth Engine sign-in. Both folders are ignored by git.

    The checks in `bench/` default to these fixtures (CI makes its own set, in `.github/workflows/ci.yml`):

    ```bash
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth_small --size 17x23 --days 12 --seed 1
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth_terra --size 80x90 --days 40 --seed 5 --no-aqua
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth_edge --size 150x200 --days 60 --seed 3 --edge
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth_odd --size 300x413 --days 75 --seed 7
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth256
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth256_480 --days 480 --combos nearest_old
    .venv-ref/bin/python bench/make_fixtures.py synthetic --name synth256_1920 --days 1920 --combos nearest_old
    ```

3. Check the new code against the golden outputs, in the development environment:

    ```bash
    cargo build --release -p snowmappy-core
    python bench/parity_all.py NAME
    ```

    `parity_all.py` runs the core on every option combination at several thread counts and calls both checks. It exits with 0 only if every row passes. To check a single output by hand, run the two checks directly:

    ```bash
    python bench/compare_outputs.py GOLDEN NEW
    python bench/check_metadata.py NEW.zarr
    ```

    `GOLDEN` is a golden folder or store, and `NEW` is the new output. Each check exits with 0 on PASS and 1 on FAIL.

After a change to the Python functions or the command line, also run `python bench/api_check.py NAME --ref-python .venv-ref/bin/python` (on Windows, `--ref-python .venv-ref\Scripts\python`). It calls 0.0.1 and the new package on the same inputs, and compares the public signatures, the returned datasets and counters, and the stores written.

Any claim about speed, memory or output size must come from `bench/run_bench.py`. It runs 0.0.1 and the new code on the same cached inputs, reports wall time, peak memory, output size and file count, and, given `--golden`, checks parity on every run.

### Building Documentation

The pages are plain Markdown: the site builds without installing or compiling the package.

```bash
# Install docs dependencies
pip install -r requirements-docs.txt

# Serve locally
mkdocs serve

# Build static site (as the documentation workflow does)
mkdocs build --strict

# Check that the Python examples in README.md and docs/ use names and parameters that exist
# (this one imports SnowMapPy: run it in the development environment)
python bench/docs_examples.py
```

---

## Making Changes

### Code Changes

1. Make your changes.
2. Run the Rust tests. After a change to the core or the writer, also run the parity checks: both must pass.
3. Update the documentation if needed, and run `bench/docs_examples.py`.
4. Commit with a clear message.

### Commit Messages

Start the subject with the part that changed, then say what changed. Give the reason in the body when it is not obvious, in lines of at most 72 characters:

```
Core: skip chunks that hold no value
MCP server: refuse inputs saved in a projected system
Docs: update the installation instructions
```

### Pull Requests

1. Push your branch:
   ```bash
   git push origin feature/your-feature-name
   ```

2. Open a Pull Request on GitHub.

3. In the description, give:
   - the changes
   - related issues
   - the testing performed (for a change to the core or the writer, the parity results)

4. Wait for review.

---

## Project Structure

```
SnowMapPy/
├── python/SnowMapPy/          # The Python package (import SnowMapPy)
│   ├── __init__.py            # Public names
│   ├── cli.py                 # The snowmappy command
│   ├── mcp.py                 # snowmappy mcp
│   ├── _numba_kernels.py      # 0.0.1 kernels, kept as public helpers
│   ├── cloud/
│   │   ├── auth.py            # Earth Engine initialisation
│   │   ├── loader.py          # Loading from Earth Engine
│   │   ├── processor.py       # Public functions, on the compiled core
│   │   └── _legacy.py         # 0.0.1 processing functions, kept as public helpers
│   └── core/                  # 0.0.1 helpers: I/O, spatial, temporal, quality, console, memory, utilities
├── crates/                    # The compiled core and its companions (Rust)
│   ├── snowmappy-core/        # Decides every output value: kernels, streaming pipeline, Zarr writer, metadata
│   ├── snowmappy-ee/          # Earth Engine client
│   ├── snowmappy-jobs/        # Run manager (start, status, cancel, resume) and result reader
│   ├── snowmappy-mcp/         # MCP server (snowmappy mcp)
│   └── snowmappy-py/          # Python bindings, built by maturin as SnowMapPy._core
├── bench/                     # Parity checks, fixture maker, benchmark
├── docs/                      # Documentation
├── Cargo.toml                 # Rust workspace
├── pyproject.toml             # Package config (built with maturin)
└── README.md                  # Main readme
```

---

## Code of Conduct

### Our Pledge

We are committed to providing a welcoming and inclusive environment for all contributors.

### Expected Behavior

- Be respectful and constructive
- Welcome newcomers
- Focus on the issue, not the person
- Accept feedback graciously

### Unacceptable Behavior

- Harassment or discrimination
- Personal attacks
- Trolling or spam

---

## Questions?

- Open a [Discussion](https://github.com/haytamelyo/SnowMapPy/discussions) on GitHub
- Email the maintainers

---

## Recognition

Contributors are recognized in:

- Release notes
- Contributors list
- Social media announcements

Thank you for helping make SnowMapPy better!
