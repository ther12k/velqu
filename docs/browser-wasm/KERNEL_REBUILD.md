# Browser kernel refresh (manual, no release authorization)

The manual job in `.github/workflows/verify.yml` builds artifacts only.
After pushing the branch, dispatch it with:

```sh
gh workflow run verify.yml --ref <branch>
```

GitHub requires the workflow to be present on the default branch, and the
selected ref must include the `workflow_dispatch` trigger and rebuild job.
A manual dispatch runs only the rebuild job, not the verification jobs. Verify
that the uploaded `browser-kernel-build/source-commit.txt` matches the
requested SHA. No publishing or deployment is implied.

The job builds `q-browser-kernel` for `wasm32-unknown-unknown` with Rust
1.96.0, creates nodejs glue with wasm-bindgen 0.2.108, updates the kernel pin,
and regenerates `conformance/browser/fixture-app/dist/` with Bun 1.4.0. It
uploads those paths and build provenance. A successful build is not test or
release evidence. Download the artifact and copy its kernel and fixture paths
into the checkout; inspect the diff and compare the included hashes. Build
reports and source maps can contain runner-specific paths and must be reviewed.

After installing the new files, refresh only the distributed-file checksum
lines in `docs/browser-wasm/evidence/q-008/checksums.sha256` and the kernel
hash fields in candidate identity and SBOM. Preserve the original candidate's
source commit, capture date and other historical claims, and add a dated
refresh note; do not present old conformance evidence as newly run. Then run
the exact-head verification and browser lanes in CI. The existing packet
assembler rewrites candidate identity and rebinds historical evidence to HEAD;
do not run it as a substitute for new evidence.

The historical benchmark manifest's proof-pack hash refers to an untracked
capture artifact that is not in the repository. Rebuilding the proof app with
the new compiler does not recreate that historical artifact. The benchmark
validator reports a mismatch for this specific gitignored generated output as
a note, not proof of the historical bytes; presence is still required. Tracked
evidence remains hash-strict. Do not replace the capture hash or run
`refresh-benchmark-manifest.py` without a new matched benchmark capture.
