# Upstream report — the patch that keeps leading zeros is never installed

**Status: not filed.** Measured on 2026-12-23 against `integration-hub-beta` at
`3d2aaeb`, with `hl7apy` 1.3.5, by running the Python.

Tracked in [`tasks.md`](../../tasks.md) as W9.

## What the Python does

- `hl7apy` renders a numeric field from the number and not from the text. In HL7
  2.3.1 `CX.2` is numeric, so `1000000001^03^^^NI` becomes `1000000001^3^^^NI`.
  PIMS is the 2.3.1 flow.
- `shared_libs/field_utils_lib/field_utils_lib/hl7apy_fidelity.py` prevents this.
  Its documentation says that importing `field_utils_lib` installs it.
- Nothing installs it. `field_utils_lib/__init__.py` does not call `install()`, and
  neither does any service. After the import, `is_installed()` is `False`.
- Its test does not notice. `test_installed_when_the_library_is_imported` passes in
  the suite, because `test_install_is_idempotent` runs first and installs the
  patch. Run alone, it fails.

## Consequence

- The XML in the message store has `3` where the sender wrote `03`.
- The PIMS transformer asks the lookup service for NHS status `3`, and the
  `pims_to_mpi_codes` table is keyed that way. This works.

**Installing the patch by itself would stop the PIMS flow.** The transformer would
then ask for `03`, which the table does not have; a failed lookup fails the
message. Remove the zeros from the lookup key, or key the table both ways, in the
same change.

## What the Rust does

Keeps the text that arrived, in `PID-3` and in the stored XML, and removes the
zeros from the lookup key only (`spec/09-transformers.md` §5.10.1a). It works with
the table as it is, whether or not the Python installs the patch.

## Decision needed from the Hub team

| Question | Answer |
| --- | --- |
| Is the deployed `pims_to_mpi_codes` table keyed without zeros, as the seed file is? | |
| Will the patch be installed, and the lookup key changed with it? | |
| Decided by, on | |
