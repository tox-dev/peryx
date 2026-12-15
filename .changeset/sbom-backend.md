---
default: patch
---

# Make the software bill of materials generator optional for local builds

Set `PYTHON_SBOM_DISABLE=1` to build a Python wheel without installing the generator. For builds without isolation that
include a software bill of materials, install the `build` dependency group first.
