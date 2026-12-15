---
default: patch
---

# Ship npm support in the Peryx binary

The 2026.1215.0 build stopped before publication because it tried to package the npm benchmark. Release builds now
package only the Peryx application. See [npm registry setup](https://peryx.readthedocs.io/en/latest/ecosystems/npm/) for
configuration examples.
