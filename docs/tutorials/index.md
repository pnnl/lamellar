---
title: Tutorials
nav_order: 4
has_children: true
---

# Tutorials

Two pages here are self-contained introductions, based on the April 2025 tutorial and updated for Lamellar
0.9.2:

- [Rust for HPC programmers](rust-primer.md): the parts of Rust that matter most when coming from C, C++ or
  Python.
- [Lamellar in one sitting](lamellar-intro.md): PEs, active messages, handles, Darcs, LamellarArrays and their
  iterators, with code that compiles against 0.9.2.

## Hands-on tutorials

The tutorials live in the [`tutorials/`](https://github.com/pnnl/lamellar/tree/master/tutorials) folder of the repository. Each one is a standalone Cargo workspace with its own pinned Lamellar version, so it keeps working as the runtime changes. Every Lamellar part
runs on a single machine with several PEs over the shared-memory backend; no cluster is needed.

| Tutorial | Contents |
|---|---|
| [Sept_2026](https://github.com/pnnl/lamellar/tree/master/tutorials/Sept_2026) | The most recent session. [Part 1: Rust fundamentals](https://github.com/pnnl/lamellar/tree/master/tutorials/Sept_2026/part1_rust_basics) (ownership, traits, generics, atomics; no Lamellar dependency) and [Part 2: intro to Lamellar](https://github.com/pnnl/lamellar/tree/master/tutorials/Sept_2026/part2_lamellar_intro) (active messages, distributed arrays, array types), with exercises and solutions |
| [July_2026](https://github.com/pnnl/lamellar/tree/master/tutorials/July_2026) | The same two-part structure, pinned to an earlier Lamellar release |
| [April_2025](https://github.com/pnnl/lamellar/tree/master/tutorials/April_2025) | An earlier single-crate tutorial with Rust examples and Lamellar exercises; its slides are now the two pages above |

Start with each part's `TUTORIAL_README.md`, which walks through the exercises in order.

## Container images

`July_2026` and `Sept_2026` each include a `Dockerfile` that installs the toolchain and native
dependencies and pre-builds the exercises. Prebuilt images will be available under
`ghcr.io/pnnl/lamellar-tutorial` when published. To build one yourself from a clone of the repository:

```sh
docker build -t lamellar-tutorial:sept2026 tutorials/Sept_2026
docker run --rm -it lamellar-tutorial:sept2026 bash
```

## After the tutorials

- The [runtime examples](https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples) cover each
  feature in a small program.
- The [Concepts](../concepts.md) page maps the programming model to the API on docs.rs.
