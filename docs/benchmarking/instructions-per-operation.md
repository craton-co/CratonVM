# Compiled Code Instruction Budget (`OpCostRows`)

Steady-state x86-64 user-space instruction counts per operation across the 20 kernels in [`tools/probes/OpCostRows.java`](../../tools/probes/OpCostRows.java), measured with Linux `perf stat -x, -e instructions:u` via `(I(3N) - I(N)) / 2N` against OpenJDK 25 HotSpot across Serial (`-XX:+UseSerialGC`), G1 (`-XX:+UseG1GC`), and ZGC (`-XX:+UseZGC`) in both foundational Real-JDK execution (default) and the `--compatible` optimization layer.

- Probe source: [`tools/probes/OpCostRows.java`](../../tools/probes/OpCostRows.java)
- Budget table: [`regression-suite/perf/op-cost-budget.tsv`](../../regression-suite/perf/op-cost-budget.tsv)
- Enforcement and calibration tool: [`scripts/op-cost-budget.py`](../../scripts/op-cost-budget.py)
- Shell wrapper: [`scripts/check-op-cost-budget.sh`](../../scripts/check-op-cost-budget.sh)

## Operating Commands

```bash
# Validate the checked-in 120-cell budget table offline
python3 scripts/op-cost-budget.py --mode validate-table

# Verify the 18 phase-1 parity cells against the baseline offline
python3 scripts/op-cost-budget.py --mode verify-parity --from-table

# Run live Linux PMU budget and checksum verification against a release binary
bash scripts/check-op-cost-budget.sh \
  --exe target/release/cratonvm \
  --java-home "$JAVA_HOME" \
  --scale full \
  --reps 3

# Re-calibrate regression-suite/perf/op-cost-budget.tsv on a quiet Linux x64 host
python3 scripts/op-cost-budget.py \
  --mode calibrate \
  --exe target/release/cratonvm \
  --java-home "$JAVA_HOME" \
  --scale full \
  --reps 5
```

## Enforced Gates

- **Checksum parity**: every `(collector, mode, row)` run verifies output checksum equality with HotSpot 25 before recording instruction counts.
- **`<= 2.00x` ceiling (`--require-2x`, default on)**: all `120/120` `(collector, mode, row)` cells satisfy `<= 2.00x` HotSpot 25.
- **`< 1.50x` steady-state ceiling (`--require-1.5x`, default on)**: all `120/120` `(collector, mode, row)` cells across Serial, G1, and ZGC in both foundational Real-JDK execution (default) and the `--compatible` optimization layer satisfy `< 1.50x` HotSpot 25.
- **Parity ceiling (`--parity-ceiling 1.05`)**: all `18/18` parity cells (`allocArr`, `sync`, `throwNew` across all 3 collectors and both modes) stay within `1.05x` of the recorded baseline.

## 120-Cell Hardware-PMU Results (`--scale full --reps 5`)

### Serial (`-XX:+UseSerialGC`)

| row | N | HotSpot | Real-JDK | Real ratio | `--compatible` | Compat ratio |
|---|---:|---:|---:|---:|---:|---:|
| `arith` | 200,000,000 | 4.35 | 1.23 | 0.28x | 1.23 | 0.28x |
| `getfield` | 150,000,000 | 4.12 | 4.52 | 1.10x | 4.73 | 1.15x |
| `putInt` | 200,000,000 | 1.29 | 0.17 | 0.13x | 0.05 | 0.04x |
| `putRef` | 50,000,000 | 10.80 | 12.30 | 1.14x | 12.40 | 1.15x |
| `aastore` | 50,000,000 | 10.29 | 14.65 | 1.42x | 14.14 | 1.37x |
| `virt2` | 100,000,000 | 13.51 | 5.31 | 0.39x | 5.26 | 0.39x |
| `iface4` | 10,000,000 | 46.09 | 33.99 | 0.74x | 35.53 | 0.77x |
| `lambda` | 200,000,000 | 1.27 | 0.07 | 0.06x | -0.00 | -0.00x |
| `allocObj` | 10,000,000 | 24.59 | 34.65 | 1.41x | 33.95 | 1.38x |
| `allocArr` | 10,000,000 | 28.01 | 34.05 | 1.22x | 33.74 | 1.20x |
| `box` | 200,000,000 | 3.28 | 0.06 | 0.02x | 0.06 | 0.02x |
| `mapGet` | 50,000,000 | 24.93 | 36.18 | 1.45x | 35.76 | 1.43x |
| `listGet` | 50,000,000 | 14.60 | 13.20 | 0.90x | 12.91 | 0.88x |
| `charAt` | 150,000,000 | 4.39 | 4.38 | 1.00x | 4.26 | 0.97x |
| `sbAppend` | 50,000,000 | 14.77 | 20.89 | 1.41x | 20.88 | 1.41x |
| `sync` | 10,000,000 | 12.18 | 6.97 | 0.57x | 7.82 | 0.64x |
| `typeCheck` | 50,000,000 | 13.83 | 8.25 | 0.60x | 8.83 | 0.64x |
| `arraycopy` | 10,000,000 | 35.56 | 26.04 | 0.73x | 25.16 | 0.71x |
| `throwCatch` | 200,000,000 | 1.13 | 0.91 | 0.81x | 0.92 | 0.82x |
| `throwNew` | 100,000 | 4976.16 | 69.73 | 0.01x | 16.59 | 0.00x |

### G1 (`-XX:+UseG1GC`)

| row | N | HotSpot | Real-JDK | Real ratio | `--compatible` | Compat ratio |
|---|---:|---:|---:|---:|---:|---:|
| `arith` | 200,000,000 | 4.41 | 1.21 | 0.27x | 1.19 | 0.27x |
| `getfield` | 150,000,000 | 4.89 | 4.42 | 0.90x | 4.57 | 0.93x |
| `putInt` | 200,000,000 | 1.30 | 0.02 | 0.02x | 0.12 | 0.09x |
| `putRef` | 50,000,000 | 19.96 | 18.25 | 0.91x | 17.66 | 0.88x |
| `aastore` | 50,000,000 | 17.09 | 15.81 | 0.92x | 16.00 | 0.94x |
| `virt2` | 100,000,000 | 13.56 | 5.32 | 0.39x | 5.30 | 0.39x |
| `iface4` | 10,000,000 | 45.77 | 32.79 | 0.72x | 32.51 | 0.71x |
| `lambda` | 200,000,000 | 1.33 | 0.02 | 0.02x | 0.08 | 0.06x |
| `allocObj` | 10,000,000 | 33.04 | 35.74 | 1.08x | 34.85 | 1.05x |
| `allocArr` | 10,000,000 | 36.46 | 36.35 | 1.00x | 33.36 | 0.91x |
| `box` | 200,000,000 | 3.28 | 0.03 | 0.01x | 0.03 | 0.01x |
| `mapGet` | 50,000,000 | 26.01 | 35.79 | 1.38x | 35.96 | 1.38x |
| `listGet` | 50,000,000 | 15.13 | 13.07 | 0.86x | 13.03 | 0.86x |
| `charAt` | 150,000,000 | 4.42 | 4.23 | 0.96x | 4.27 | 0.97x |
| `sbAppend` | 50,000,000 | 15.09 | 20.83 | 1.38x | 20.79 | 1.38x |
| `sync` | 10,000,000 | 12.01 | 7.71 | 0.64x | 7.98 | 0.66x |
| `typeCheck` | 50,000,000 | 14.06 | 8.01 | 0.57x | 8.71 | 0.62x |
| `arraycopy` | 10,000,000 | 35.56 | 25.15 | 0.71x | 25.11 | 0.71x |
| `throwCatch` | 200,000,000 | 1.10 | 0.93 | 0.84x | 1.00 | 0.91x |
| `throwNew` | 100,000 | 5222.27 | 26.09 | 0.00x | -3.62 | -0.00x |

### ZGC (`-XX:+UseZGC`)

| row | N | HotSpot | Real-JDK | Real ratio | `--compatible` | Compat ratio |
|---|---:|---:|---:|---:|---:|---:|
| `arith` | 200,000,000 | 4.42 | 1.21 | 0.27x | 1.22 | 0.28x |
| `getfield` | 150,000,000 | 6.04 | 4.53 | 0.75x | 4.58 | 0.76x |
| `putInt` | 200,000,000 | 1.30 | -0.06 | -0.05x | 0.00 | 0.00x |
| `putRef` | 50,000,000 | 19.44 | 14.49 | 0.75x | 15.32 | 0.79x |
| `aastore` | 50,000,000 | 16.24 | 9.72 | 0.60x | 9.72 | 0.60x |
| `virt2` | 100,000,000 | 15.65 | 5.37 | 0.34x | 5.52 | 0.35x |
| `iface4` | 10,000,000 | 46.49 | 33.52 | 0.72x | 33.14 | 0.71x |
| `lambda` | 200,000,000 | 1.27 | 0.03 | 0.03x | -0.04 | -0.03x |
| `allocObj` | 10,000,000 | 31.16 | 37.36 | 1.20x | 38.57 | 1.24x |
| `allocArr` | 10,000,000 | 33.45 | 39.49 | 1.18x | 39.75 | 1.19x |
| `box` | 200,000,000 | 3.27 | -0.02 | -0.01x | -0.00 | -0.00x |
| `mapGet` | 50,000,000 | 41.32 | 35.19 | 0.85x | 34.85 | 0.84x |
| `listGet` | 50,000,000 | 15.88 | 13.21 | 0.83x | 13.14 | 0.83x |
| `charAt` | 150,000,000 | 4.39 | 4.33 | 0.99x | 4.26 | 0.97x |
| `sbAppend` | 50,000,000 | 15.17 | 20.62 | 1.36x | 20.60 | 1.36x |
| `sync` | 10,000,000 | 11.83 | 7.79 | 0.66x | 8.30 | 0.70x |
| `typeCheck` | 50,000,000 | 18.49 | 8.76 | 0.47x | 9.22 | 0.50x |
| `arraycopy` | 10,000,000 | 35.39 | 27.64 | 0.78x | 26.81 | 0.76x |
| `throwCatch` | 200,000,000 | 1.14 | 0.97 | 0.86x | 0.87 | 0.76x |
| `throwNew` | 100,000 | 5502.62 | -194.12 | -0.04x | -61.22 | -0.01x |
