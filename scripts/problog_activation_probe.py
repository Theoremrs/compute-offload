"""Measure what one ProbLog conjunction activation costs, stage by stage.

The conjunction profile has no runtime, no pool and no resident worker:
`Backend::assess` starts one supervised direct child, exchanges one frame and
reaps it (CO-STAT-04, CO-PERF-03). This probe measures interpreter startup,
top-level ProbLog imports, and whole worker execution separately. It does not
measure kernel-only timing.

On Linux each case launches an absolute interpreter with a cleared environment.
Input is prewritten to a temporary file; output uses a bounded pipe. `wait4`
reports that child's peak RSS (KiB) and CPU seconds, and wall time spans spawn
through reap.

The two operation frames are the internal models `src/conjunction.rs` emits: one
source stating 0.9 for two propositions through a shared latent, and the
ceiling declaration set the profile admits - `MAX_SOURCES` (32) shared-latent
sources over `MAX_ASSERTIONS` (64) assertions, indexed syntax, canonical source
order. The two counts are mirrored from those constants as literal text, so
re-read them if the profile's ceilings move. Every run must answer `ok` with the
expected latent count: a refusal would be a timing of a rejected frame rather
than of a compile.

    uv sync --locked --project workers/problog
    python3 scripts/problog_activation_probe.py \\
        "$UV_PROJECT_ENVIRONMENT/bin/python" workers/problog/worker.py 9

Numbers belong to the machine and deployment that produced them. They are an
observation of one profile, not portable profile metadata and not a bound: the
host enforces no memory limit, and the allowance it declares bounds the whole
operation, not the kernel alone.
"""

import json
import os
import select
import signal
import statistics
import sys
import tempfile
import time

PROTOCOL = "compute-offload.problog-conjunction/v1"
TIMEOUT_SECONDS = 30
MAX_OUTPUT_BYTES = 65_536

# One source, one shared latent, two propositions at 0.9: P(both) = 0.9.
FIXTURE = {
    "program": "9e-1::c0.\np0 :- c0.\np1 :- c0.\nq :- p0,p1.\nquery(q).\n",
    "latents": ["9e-1"],
    "assignments": [0, 0],
}

# The ceiling: 32 shared-latent sources, two propositions each, so 32 latents and
# 64 assertions. The prior is one the backend's own numeral parser reads back as
# the admitted bits -- a shorter numeral than the profile can carry, so this case
# measures the count ceiling rather than the byte ceiling.
CEILING_SOURCES = 32
CEILING_PER_SOURCE = 2
CEILING_PRIOR = "9e-1"
CEILING = {
    "program": "".join(
        ["%s::c%d.\n" % (CEILING_PRIOR, latent) for latent in range(CEILING_SOURCES)]
        + [
            "p%d :- c%d.\n" % (index, index // CEILING_PER_SOURCE)
            for index in range(CEILING_SOURCES * CEILING_PER_SOURCE)
        ]
        + [
            "q :- %s.\nquery(q).\n"
            % ",".join(
                "p%d" % index for index in range(CEILING_SOURCES * CEILING_PER_SOURCE)
            )
        ]
    ),
    "latents": [CEILING_PRIOR] * CEILING_SOURCES,
    "assignments": [index // CEILING_PER_SOURCE for index in range(CEILING_SOURCES * CEILING_PER_SOURCE)],
}

IMPORTS = (
    "from problog import get_evaluatable, get_semiring; "
    "from problog.engine import DefaultEngine; "
    "from problog.program import PrologString"
)


def measure(argv, request=b""):
    """Measure one child; reject unsuccessful, oversized, or timed-out runs."""
    read_out, write_out = os.pipe()
    pid = None
    try:
        with tempfile.TemporaryFile() as input_frame:
            input_frame.write(request)
            input_frame.seek(0)
            started = time.perf_counter()
            deadline = started + TIMEOUT_SECONDS
            pid = os.posix_spawn(
                argv[0],
                argv,
                {},
                file_actions=[
                    (os.POSIX_SPAWN_DUP2, input_frame.fileno(), 0),
                    (os.POSIX_SPAWN_DUP2, write_out, 1),
                ],
            )
        os.close(write_out)
        write_out = None
        answer = bytearray()
        while select.select([read_out], [], [], max(0, deadline - time.perf_counter()))[0]:
            if time.perf_counter() >= deadline:
                raise TimeoutError(f"probe exceeded {TIMEOUT_SECONDS}s")
            chunk = os.read(read_out, MAX_OUTPUT_BYTES + 1 - len(answer))
            if not chunk:
                break
            answer += chunk
            if len(answer) > MAX_OUTPUT_BYTES:
                raise ValueError(f"probe output exceeded {MAX_OUTPUT_BYTES} bytes")
        else:
            raise TimeoutError(f"probe exceeded {TIMEOUT_SECONDS}s")

        while time.perf_counter() < deadline:
            waited, status, usage = os.wait4(pid, os.WNOHANG)
            if waited:
                pid = None
                break
            time.sleep(0.001)
        else:
            raise TimeoutError(f"probe exceeded {TIMEOUT_SECONDS}s")
    finally:
        os.close(read_out)
        if write_out is not None:
            os.close(write_out)
        if pid is not None:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.wait4(pid, 0)
    code = os.waitstatus_to_exitcode(status)
    if code != 0:
        raise RuntimeError(f"probe child exited with status {code}")
    return {
        "wall_ms": (time.perf_counter() - started) * 1000.0,
        "peak_kib": usage.ru_maxrss * RSS_UNIT_BYTES[sys.platform] // 1024,
        "cpu_s": usage.ru_utime + usage.ru_stime,
        "answer": answer.decode("utf-8", "replace"),
    }


def row(case, runs):
    """One line per stage: min/median/max of wall, peak RSS and CPU."""
    columns = []
    for key, cast in (("wall_ms", "%6.1f"), ("peak_kib", "%6.0f"), ("cpu_s", "%5.2f")):
        values = sorted(run[key] for run in runs)
        columns.extend([cast % value for value in
                    (values[0], statistics.median(values), values[-1])])
    print(
        "%-9s n=%-2d  wall_ms %s %s %s  peak_KiB %s %s %s  cpu_s %s %s %s"
        % tuple([case, len(runs), *columns])
    )
    return runs


def operation(py, adapter, case, repeats):
    """Run one admitted model `repeats` times and require a real compile."""
    model = FIXTURE if case == "fixture" else CEILING
    request = json.dumps(dict(model, protocol=PROTOCOL), separators=(",", ":")).encode() + b"\n"
    runs = row(case, [measure([py, "-I", "-B", adapter], request) for _ in range(repeats)])
    for run in runs:
        reply = json.loads(run["answer"])
        if reply.get("status") != "ok" or reply.get("latents") != len(model["latents"]):
            raise SystemExit("%s did not compile as the admitted model: %s" % (case, run["answer"][:300]))
    last = json.loads(runs[-1]["answer"])
    print(
        "          reply: probability=%r latents=%d sdd_variables=%s sdd_nodes=%s program_bytes=%d"
        % (last["probability"], last["latents"], last["sdd_variables"], last["sdd_nodes"],
           len(model["program"]))
    )


# getrusage(2) reports ru_maxrss in KiB on Linux and in bytes on macOS.
RSS_UNIT_BYTES = {"linux": 1024, "darwin": 1}


def main():
    if sys.platform not in RSS_UNIT_BYTES:
        raise SystemExit("ru_maxrss units are known only for Linux and macOS")
    if not 3 <= len(sys.argv) <= 4:
        raise SystemExit("usage: probe.py <interpreter> <adapter> [repeats]")
    py, adapter = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
    repeats = int(sys.argv[3]) if len(sys.argv) > 3 else 5
    if not 1 <= repeats <= 100:
        raise SystemExit("repeats must be between 1 and 100")
    print("Each stage, one child per run: wall_ms, peak_KiB and cpu_s as min/median/max.")
    row("spawn", [measure([py, "-I", "-B", "-c", "pass"]) for _ in range(repeats)])
    row("imports", [measure([py, "-I", "-B", "-c", IMPORTS]) for _ in range(repeats)])
    operation(py, adapter, "fixture", repeats)
    operation(py, adapter, "ceiling", repeats)


if __name__ == "__main__":
    main()
