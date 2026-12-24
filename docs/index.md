---
title: Home
layout: home
nav_order: 1
description: "Lamellar: an asynchronous tasking and PGAS runtime for HPC, written in Rust."
permalink: /
---

# Lamellar
{: .fs-9 }

An asynchronous tasking and partitioned global address space (PGAS) runtime for high-performance computing,
written in Rust.
{: .fs-6 .fw-300 }

[Get started](getting-started.md){: .btn .btn-primary .fs-5 .mb-4 .mb-md-0 .mr-2 }
[API reference on docs.rs](https://docs.rs/lamellar){: .btn .fs-5 .mb-4 .mb-md-0 .mr-2 }
[GitHub](https://github.com/pnnl/lamellar){: .btn .fs-5 .mb-4 .mb-md-0 }

---

## What Lamellar is

Lamellar explores Rust as an alternative to C and C++ for HPC. A Lamellar program runs as a set of
*processing elements* (PEs, comparable to MPI ranks), on one workstation or across many nodes of a cluster, and
the same code runs unchanged on both. Lamellar is developed at Pacific Northwest National Laboratory (PNNL) and
is published on [crates.io](https://crates.io/crates/lamellar) as the `lamellar` crate (latest release:
{{ site.lamellar_version }}).

## Design goals

- **Safety from the language.** Use Rust's ownership, `Send`/`Sync` and lifetimes to rule out classes of
  data races and use-after-free bugs in distributed code, and keep `unsafe` interfaces clearly marked.
- **Asynchrony first.** Remote operations return handles that can be awaited, spawned or blocked on, so
  communication and computation overlap by default.
- **High-level and low-level PGAS together.** Distributed arrays with iterators and collectives for most code;
  one-sided memory regions for code that needs direct control.
- **Portable across networks.** One program, several interchangeable network backends, selected by a Cargo
  feature and switchable at run time.
- **Easy to launch.** Binaries can start their own PEs under the cluster launcher, or run under a launcher you
  start yourself.
- **Interoperability.** `lamellar-openshmem` runs unmodified C and C++ OpenSHMEM 1.4 programs on the Lamellar
  runtime.

## Where to go next

| If you want to... | Go to |
|---|---|
| Install Lamellar, pick a backend and launch a job | [Getting started](getting-started.md) |
| Understand the programming model | [Concepts](concepts.md) |
| Learn hands-on | [Tutorials](tutorials/index.md) |
| See the formal API definitions | [docs.rs/lamellar](https://docs.rs/lamellar) |
| Use numerical solvers, PDE discretisations or data analysis on Lamellar | [Packages](packages/index.md) |
| Cite Lamellar, or read its papers and watch its talks | [Papers and talks](papers/index.md) |
| Understand how parts of Lamellar are built and checked | [Technical notes](notes/index.md) |
| See how Lamellar relates to other runtimes | [Related work](related-work.md) |
| Check what changed in a release | [Releases](releases.md) |

Lamellar is research software under active development. Issues and pull requests are welcome on
[GitHub](https://github.com/pnnl/lamellar/issues).
