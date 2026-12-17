Rust OpenFabrics Interface Transport Layer (ROFI)
=================================================

The Rust OpenFabrics library is a transport layer for the Rust runtime based on the [OpenFabrics Interface (OFI)](https://www.openfabrics.org) standard.

SUMMARY
-------

ROFI is a transport layer based on libfabtrics that is meant to facilitate data transfers in distributed environmnets. ROFI's goal is to provide a high-level abstraction compared to OFI but not to implement sophisticated communication protocols, which are supposed to be implemented at higher levels of the software stack.

In particular, ROFI has been desiged to integrate well with [Rust](https://www.rust-lang.org) code, minimizing the reasons that may complicate Rust-C integration (see Rust [FFI](https://doc.rust-lang.org/nomicon/ffi.html) and [bindgen](https://github.com/rust-lang/rust-bindgen)).

ROFI provide support for synchronous and asynchronous RDMA-based APIs (i.e., PUT and GET) and treats messages as a sequence of bytes, without interpreting the actual contenct or semantics.

NEWS
----
July 2026: Fourth alpha release
Feb 2024: Third alpha release
May 2021: Second alpha release
Feb 2020: First alpha release

BUILD REQUIREMENTS
------------------
ROFI requires the following dependencies:

* [GNU Autotools](https://www.gnu.org/software/automake/manual/html_node/Autotools-Introduction.html): To build and install ROFI package
* [libfabric](https://github.com/ofiwg/libfabric): OFI library
* [libibverbs](https://github.com/linux-rdma/rdma-core/tree/master/libibverbs): Infiniband VERBS support
* [UTHash](https://github.com/troydhanson/uthash): Runtime hashtable
* [libatomic](https://github.com/gcc-mirror/gcc/tree/master/libatomic): Atomic operations, generally installed on Linux development clusters
* librt: Extended realtime library, generally installed on Linux development clusters
* libpthread: POSIX thread library, generally installed on Linux development clusters

At the time of release, ROFI has been tested with the following external packages:

| **GCC** | **OFI**   | **IB VERBS**  | **MPI**       | **SLURM** |
|--------:|----------:|--------------:|--------------:|----------:|
| 8.5.0   | 1.20.0     | 1.14         | mvapich2/2.3.6| 17.02.7   |

BUILDING PACKAGE
----------------
In the following, assume that ROFI source code has been downloaded in $(SRCDIR)

0. If ROFI has been cloned from the GIT repository, generate the configure script:

`autoreconf --install`

1. Uthash is vendored in `uthash/`; no submodule step is needed.

2. Configure ROFI for your system:  

`./configure --prefix=${HOME}/workspace CPPFLAGS=-I$USER_INC CFLAGS=-O3 LDFLAGS=-L$USER_LIBS`

where `$USER_INC` and `$USER_LIBS` point to the installation directories for header files (e.g., uthash.h) and libraries (e.g., libfabrics.so) of dependencies. Passing `--enable-debug` during configuration will enable ROFI to emit debugging information during execution (NOTE: debug logs, if enabled, will be verbose). Other useful options include:

* `--prefix`: installation path
* `--enable-debug`: emit debugging information at runtime, enabling this option add `-O0` to `CFLAGS`
* `--enable-stats`: emit statistics during execution

Compiler and linking options can be expressed using the following enviromental variables:

* `CC`:       C compiler command
* `CFLAGS`:   C compiler flags
* `LDFLAGS`:  linker flags
* `LIBS`:     libraries to pass to the linker
* `CPPFLAGS`: (Objective) C/C++ preprocessor flags

Running

`./configure --help`

shows the list of available options and flags:

```
`configure' configures Rust OFI Library 0.3 to adapt to many kinds of systems.

Usage: ./configure [OPTION]... [VAR=VALUE]...

To assign environment variables (e.g., CC, CFLAGS...), specify them as
VAR=VALUE.  See below for descriptions of some of the useful variables.

Defaults for the options are specified in brackets.

Configuration:
  -h, --help              display this help and exit
      --help=short        display options specific to this package
      --help=recursive    display the short help of all the included packages
  -V, --version           display version information and exit
  -q, --quiet, --silent   do not print `checking ...' messages
      --cache-file=FILE   cache test results in FILE [disabled]
  -C, --config-cache      alias for `--cache-file=config.cache'
  -n, --no-create         do not create output files
      --srcdir=DIR        find the sources in DIR [configure dir or `..']

Installation directories:
  --prefix=PREFIX         install architecture-independent files in PREFIX
                          [/usr/local]
  --exec-prefix=EPREFIX   install architecture-dependent files in EPREFIX
                          [PREFIX]

By default, `make install' will install all the files in
`/usr/local/bin', `/usr/local/lib' etc.  You can specify
an installation prefix other than `/usr/local' using `--prefix',
for instance `--prefix=$HOME'.

For better control, use the options below.

Fine tuning of the installation directories:
  --bindir=DIR            user executables [EPREFIX/bin]
  --sbindir=DIR           system admin executables [EPREFIX/sbin]
  --libexecdir=DIR        program executables [EPREFIX/libexec]
  --sysconfdir=DIR        read-only single-machine data [PREFIX/etc]
  --sharedstatedir=DIR    modifiable architecture-independent data [PREFIX/com]
  --localstatedir=DIR     modifiable single-machine data [PREFIX/var]
  --libdir=DIR            object code libraries [EPREFIX/lib]
  --includedir=DIR        C header files [PREFIX/include]
  --oldincludedir=DIR     C header files for non-gcc [/usr/include]
  --datarootdir=DIR       read-only arch.-independent data root [PREFIX/share]
  --datadir=DIR           read-only architecture-independent data [DATAROOTDIR]
  --infodir=DIR           info documentation [DATAROOTDIR/info]
  --localedir=DIR         locale-dependent data [DATAROOTDIR/locale]
  --mandir=DIR            man documentation [DATAROOTDIR/man]
  --docdir=DIR            documentation root [DATAROOTDIR/doc/rofi]
  --htmldir=DIR           html documentation [DOCDIR]
  --dvidir=DIR            dvi documentation [DOCDIR]
  --pdfdir=DIR            pdf documentation [DOCDIR]
  --psdir=DIR             ps documentation [DOCDIR]

Program names:
  --program-prefix=PREFIX            prepend PREFIX to installed program names
  --program-suffix=SUFFIX            append SUFFIX to installed program names
  --program-transform-name=PROGRAM   run sed PROGRAM on installed program names

System types:
  --build=BUILD     configure for building on BUILD [guessed]
  --host=HOST       cross-compile to build programs to run on HOST [BUILD]

Optional Features:
  --disable-option-checking  ignore unrecognized --enable/--with options
  --disable-FEATURE       do not include FEATURE (same as --enable-FEATURE=no)
  --enable-FEATURE[=ARG]  include FEATURE [ARG=yes]
  --enable-silent-rules   less verbose build output (undo: "make V=1")
  --disable-silent-rules  verbose build output (undo: "make V=0")
  --enable-dependency-tracking
                          do not reject slow dependency extractors
  --disable-dependency-tracking
                          speeds up one-time build
  --enable-shared[=PKGS]  build shared libraries [default=yes]
  --enable-static[=PKGS]  build static libraries [default=yes]
  --enable-fast-install[=PKGS]
                          optimize for fast installation [default=yes]
  --disable-libtool-lock  avoid locking (might break parallel builds)
  --enable-debug          Enable debugging mode (default: disabled)
  --enable-stats          Enable statistics (default: disabled)

Optional Packages:
  --with-PACKAGE[=ARG]    use PACKAGE [ARG=yes]
  --without-PACKAGE       do not use PACKAGE (same as --with-PACKAGE=no)
  --with-pic[=PKGS]       try to use only PIC/non-PIC objects [default=use
                          both]
  --with-aix-soname=aix|svr4|both
                          shared library versioning (aka "SONAME") variant to
                          provide on AIX, [default=aix].
  --with-gnu-ld           assume the C compiler uses GNU ld [default=no]
  --with-sysroot[=DIR]    Search for dependent libraries within DIR (or the
                          compiler's sysroot if not specified).

Some influential environment variables:
  CC          C compiler command
  CFLAGS      C compiler flags
  LDFLAGS     linker flags, e.g. -L<lib dir> if you have libraries in a
              nonstandard directory <lib dir>
  LIBS        libraries to pass to the linker, e.g. -l<library>
  CPPFLAGS    (Objective) C/C++ preprocessor flags, e.g. -I<include dir> if
              you have headers in a nonstandard directory <include dir>
  LT_SYS_LIBRARY_PATH
              User-defined run-time library search path.
  CPP         C preprocessor

Use these variables to override the choices made by `configure' or to help
it to find libraries and programs with nonstandard names/locations.

Report bugs to <roberto.gioiosa@pnnl.gov>.
```

3. Compile ROFI

`make`

4. Compile and run unit tests (optional but recommended). the ROFI package comes with a set of unit tests that can be used to assess whether the compilation and linking process have been successful and that all external dependencies have been met.

`make check`

will produce a report for each test:

```
Applications/Xcode.app/Contents/Developer/usr/bin/make  check-TESTS
PASS: rofi_init
PASS: rofi_put
PASS: rofi_get
PASS: rofi_alloc
PASS: rofi_pp
PASS: rofi_put_bw
============================================================================
Testsuite summary for Rust OFI Library 0.1
============================================================================
# TOTAL: 6
# PASS:  6
# SKIP:  0
# XFAIL: 0
# FAIL:  0
# XPASS: 0
# ERROR: 0
============================================================================
```
These tests are only meant to check that the ROFI library has been successfull built and it is operational.  We assume users will want also to verify that ROFI works in a particular distributed environment.  Please see the TESTING section below.

5. Install ROFI

`make install`

This command will install ROFI in standard location or in the location specified with `--prefix`.

DOCUMENTATION
-------------
To build the documentation, go to `$(SRCDIR)/docs` and type:

`make`

This will produce the support files to build HTML and PDF documentation. To actually build the reference manual, move to the appropriated directory (`html` or `latex`) and type:

`make`

For example, issuing the command in the `latex` directory will generate documentation in PDF format (`refman.pdf`).

TESTING
-------
Most of the tests below require two compute nodes to be executed. Here is a simple proceedure to run the tests on a compute cluster with the [SLURM](https://slurm.schedmd.com) job manager. Please, refer to the job manager documentaiton for details on how to run command on different clusters. ROFI obtains job information (size, distribution, etc.) from the job manager and runtime launcher (e.g., MPI, please refer to the BUILING REQUIREMENTS section for a list of tested software library versions known to work with ROFI).

1. Allocates two compute nodes on the cluster:

`salloc -N 2 -p compute`

2. Run ROFI test using `mpiexec` launcher:

`mpiexec -n 2 ./tests/rofi_<test>`

where `<test>` in {`alloc, get, init, pp, put, put_bw`}. For example, to run a simple init test (check libraries, providers, etc.), run:

`mpiexec -n 2 ./tests/rofi_init`

SUPPORTED PROVIDERS
-------------------
ROFI is currently actively tested with libfabric `verbs` provider.  The `tcp` provider is experimentally supported, when running with the `tcp` provider expect limited performance.

To select a provider, add the provider name to the `rofi_init()` function. For example, to select the `verbs` provider, call:

`rofi_init("verbs")`

then a test on a single node can be started in the same way as for distributed systems. For example,

`mpiexec -n 2 -ppn 2 ./tests/rofi_put`

launches two ROFI processes on the same compute node, while the command:

`mpiexec -n 2 -ppn 1 ./tests/rofi_put`


In the case no option is specified with `rofi_init()`, ROFI selects the first provider that satisfies its requirements. This is usually the best one, though libfabric does not _guarantee_ that. If a **specific** provider is requested that is not available in the system, ROFI warns the user the provider is not available and defaults to one that satisfies ROFI's requirements (typically `tcp`).

PEER FAILURE AND THE WAIT DEADLINE (`ROFI_WAIT_TIMEOUT_MS`)
-----------------------------------------------------------
By default ROFI waits forever. `rofi_wait()`, a blocking put or get (`rofi_iput()`, `rofi_iget()`, `ROFI_SYNC`),
`rofi_send()`/`rofi_recv()`, `rofi_barrier()`, the collective allocations (`rofi_alloc()`, `rofi_sub_alloc()`,
`rofi_register_external()`) and the collectives all block until the other PEs and the network have done their part.
When a peer process dies, an operation in flight to it may never complete and never report an error (on verbs this is
what a get or fetch-atomic to a dead peer does), and the survivors then hang in that wait.

Setting `ROFI_WAIT_TIMEOUT_MS=<milliseconds>` in the environment of every PE gives each blocking wait a deadline:

* **What counts as a timeout.** A wait gives up once it has made *no progress* for the whole interval. Progress is
  measured per wait: for a wait on outstanding puts, gets or atomics, any of them completing (successfully or not);
  for the collective exchange and joins, any completion or event read; for a post that the provider keeps refusing
  with `-FI_EAGAIN`, the post going through. The clock restarts every time the wait progresses, so a slow but live
  peer whose operations keep completing is never cut off, however long the whole wait takes.
* **Barriers and collectives** have no intermediate progress: the deadline counts from the moment a PE starts waiting
  for a partner's barrier token, or from the post of a collective. A partner that reaches the barrier or collective
  more than the deadline later (load imbalance) is taken for failed. Choose the deadline well above the longest
  expected skew between PEs, and above the time of the longest single transfer.
* **What a timeout does.** The wait returns `-FI_ETIMEDOUT` (-110), and ROFI marks itself *failed* on that PE, for
  good: from then on every call that communicates (`rofi_put`, `rofi_get`, their blocking forms, the atomics,
  `rofi_send`/`rofi_recv`, `rofi_wait`, `rofi_flush`, the allocations and the collectives) returns -110 at once.
  `rofi_barrier()`, which cannot return an error, prints a message and **aborts the process** instead of returning
  as if the barrier had completed. Local calls (sizes, address translation, `rofi_release`) still work. The first
  timeout prints a one-line explanation on stderr.
* **What is safe afterwards.** Treat the job as failed. The operations the wait was for are still outstanding: a get
  that completes late can still write into its destination buffer, so do not reuse those buffers, and do not
  expect data from other PEs to be there. The only safe continuations are to exit, or to call `rofi_finit()`, which
  then releases this PE's resources without the collective steps that would wait for the dead peer, and returns -1.
  Closing the endpoint ends the outstanding operations.
* **Choosing the value.** Pick it much larger than any legitimate pause: tens of seconds (for example 30000-60000)
  are a reasonable start. Unset, empty or `0` means no deadline (the default); a value that is not a number is
  ignored with a warning. Every PE should use the same value.

The Lamellar `rofi_c` backend turns a timeout into a panic (`rofi_c_wait failed with error code: -110`, or a
message that ROFI failed on this PE), which ends the PE.

HISTORY
-------
- version 0.4:
  - add PMIx backend and autotools integration alongside PMI2
  - atomic operation API refactor (add_u32, alignment/EGAIN fixes) with dedicated tests
  - CXI provider support and libfabric version detection during configure
  - more robust remote operation completion detection, race-condition fix before final init barrier
  - route memory region exchanges through ROFI sub_exchange rather than the PMI-based exchange
  - additional randperm/index-gather test coverage
- version 0.3:
  - cleaned up and simplified implementation
  - use FI_COLLECTIVE to support memregion allocation on a sub set of pes
- version 0.2:
  - improved performance
  - support for verbs provider
- version 0.1:
  - Basic init/finit functionalities
  - Basic memory management (heap and data section)
  - Initial communication primitives (sync/async PUT/GET, wait)
  - Unit tests
  
  
NOTES
-----

STATUS
------
ROFI is still under development, thus not all intended features are yet
implemented.

CONTACTS
--------
Current Team Members

Ryan Friese     - ryan.friese@pnnl.gov  
Mark Raugas     - mark.raugas@pnnl.gov  

Past Team Members

Roberto Gioiosa

## License

This project is licensed under the BSD License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

This work was supported by the High Performance Data Analytics (HPDA) Program at Pacific Northwest National Laboratory (PNNL),
a multi-program DOE laboratory operated by Battelle.
