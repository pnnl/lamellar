# lamellar-openshmem-wrappers

Compiler wrappers (`shmemcc`, `oshcc`, `shmemcxx`, `oshcxx`) and launcher (`oshrun`, `shmemrun`) for the
[lamellar-openshmem](https://github.com/pnnl/lamellar/tree/master/lamellar-openshmem) OpenSHMEM library.

They need an installed `libshmem` (`cargo cinstall` in `lamellar-openshmem`); they do not build or contain it.
Install them with `cargo install lamellar-openshmem-wrappers --root <prefix>` into the same prefix as the library.
