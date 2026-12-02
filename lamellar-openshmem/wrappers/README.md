# lamellar-openshmem-tools

Compiler wrappers (`shmemcc`, `oshcc`, `shmemcxx`, `oshcxx`), launcher (`oshrun`, `shmemrun`) and installer (`lamellar-openshmem-install`) for the
[lamellar-openshmem](https://github.com/pnnl/lamellar/tree/master/lamellar-openshmem) OpenSHMEM library.

They need an installed `libshmem` (`cargo cinstall` in `lamellar-openshmem`); they do not build or contain it.
Install the wrappers with `cargo install lamellar-openshmem-tools --root <prefix>`, then build and install the
library into the same prefix with `<prefix>/bin/lamellar-openshmem-install --features <backend>` (it runs `cargo cinstall`,
so it needs cargo-c).
