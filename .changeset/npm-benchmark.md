---
default: patch
---

# Exclude the npm benchmark from release archives

The release build failed because it expected `peryx-bench-npm`, which Cargo builds only with the `bench` feature.
