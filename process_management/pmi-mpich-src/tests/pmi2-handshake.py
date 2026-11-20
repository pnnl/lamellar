#!/usr/bin/env python3
"""Exercise the real vendored PMI2_Init against a strict, local wire server.

Compile a probe against the vendored libpmi2, then run this on a compute node:
  python3 -I tests/pmi2-handshake.py /path/to/probe
The probe must call PMI2_Init/Finalize and exit nonzero on an error.
No launcher, mock client, or Slurm installation is required.
"""
import os
import socket
import subprocess
import sys


def recv_exact(sock, count):
    data = b""
    while len(data) < count:
        part = sock.recv(count - len(data))
        assert part, "client closed before complete command"
        data += part
    return data


def recv_v2(sock):
    count = int(recv_exact(sock, 6))
    return recv_exact(sock, count).decode("ascii")


def send_v2(sock, command):
    payload = command.encode("ascii")
    sock.sendall(("%6d" % len(payload)).encode("ascii") + payload)


for jobid, malformed_response in [(None, False), ("1234.5", False),
                                    ("job_" + "x" * 256, False),
                                    ("1234.5", True),
                                    ("bad;injected=value", False),
                                    ("bad\njob", False),
                                    ("x" * 1024, False)]:
    server, client = socket.socketpair()
    env = os.environ.copy()
    for key in ["PMI_JOBID", "PMI_PORT", "PMIX_NAMESPACE", "PMIX_RANK"]:
        env.pop(key, None)
    env.update(PMI_FD=str(client.fileno()), PMI_RANK="0", PMI_SIZE="1")
    if jobid is not None:
        env["PMI_JOBID"] = jobid
    process = subprocess.Popen([sys.argv[1]], env=env, pass_fds=(client.fileno(),))
    client.close()
    try:
        init = b""
        while not init.endswith(b"\n"):
            init += recv_exact(server, 1)
        assert b"pmi_version=2" in init
        server.sendall(b"cmd=response_to_init rc=0 pmi_version=2 pmi_subversion=0\n")
        if jobid is not None and (any(c in jobid for c in ";\r\n") or len(jobid) >= 1024):
            assert process.wait() == 1, "invalid PMI_JOBID was accepted"
            assert not server.recv(1), "invalid jobid emitted a fullinit request"
            print("PASS invalid PMI_JOBID rejected (length={})".format(len(jobid)))
            continue
        fields = dict(item.split("=", 1) for item in recv_v2(server).strip(";\0").split(";") if item)
        assert fields["cmd"] == "fullinit" and fields["pmirank"] == "0", fields
        if jobid is None:
            assert "pmijobid" not in fields and "threaded" not in fields, fields
        else:
            assert fields["pmijobid"] == jobid and fields["threaded"] == "FALSE", fields
        if malformed_response:
            # The real init client must propagate a missing required field,
            # not return success with uninitialized rank/size outputs.
            send_v2(server, "cmd=fullinit-response;rc=0;size=1;appnum=0;pmiverbose=0;")
            assert process.wait() == 1, "malformed fullinit response was accepted"
        else:
            send_v2(server, "cmd=fullinit-response;rc=0;rank=0;size=1;appnum=0;pmiverbose=0;")
            assert recv_v2(server).startswith("cmd=finalize;"), "expected finalize"
            send_v2(server, "cmd=finalize-response;rc=0;")
            assert process.wait() == 0
        print("PASS fullinit: jobid_length={}, malformed_response={}".format(
            None if jobid is None else len(jobid), malformed_response))
    finally:
        server.close()
        if process.poll() is None:
            process.kill()
            process.wait()
