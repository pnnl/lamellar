#!/usr/bin/env python3
"""Verify a built ROFI shim cannot interpose an application's PMI client.

Usage: python3 -I tools/check-pmi-namespace.py /prefix/lib/libpmi_simple.a
       [additional static archives/shared shim libraries ...]
Run against both wire-PMI1 and PMIx-backed builds. Examines every archive
member, including helpers not pulled into a particular final executable.
"""
import subprocess
import sys

for library in sys.argv[1:]:
    result = subprocess.check_output(
        ["nm", "-g", "--defined-only", library], universal_newlines=True)
    symbols = set()
    for line in result.splitlines():
        fields = line.split()
        if len(fields) >= 3 and len(fields[-2]) == 1:
            symbols.add(fields[-1])
    # PMIx_* / PMIX_* belong to the actual PMIx dependency, not the private
    # PMI1 shim (static PMIx can be folded into a shared libpmi_simple).
    collisions = sorted(s for s in symbols if s.startswith("PMI")
                        and not s.startswith(("PMIx_", "PMIX_")))
    assert not collisions, "{} exports unnamespaced PMI symbols: {}".format(library, collisions)
    assert "rofi_pmi_Init" in symbols, "missing private PMI init in " + library
    assert "rofi_pmiu_printf" in symbols, "missing private PMI helpers in " + library
    print("PASS {}: {} defined global symbols, no PMI/PMIU exports".format(library, len(symbols)))
if len(sys.argv) == 1:
    sys.exit("pass one or more built libpmi_simple archives/shared libraries")
