"""The pinned ProbLog adapter for one positive conjunction over source-labelled
assertions.

One JSON request line in, one JSON response line out, then exit. The host admits
the declaration set before dispatch, so this adapter only proves that the text it
is handed is exactly the model the host says it emitted, compiles it with the one
compiler named here, and returns either a number or a typed refusal. No caller
text reaches ProbLog: the model is indexed facts and one conjunction query.

Lifecycle, stated as evidence rather than as isolation. `sdd` compiles and
evaluates inside this process through PySDD, so the native work happens in the
direct child the host's `WorkerCommand` deadline and kill already supervise; that
is why this profile pins it. ProbLog 2.3.0 also ships `ddnnf`/`nnf`, which shells
out to the bundled native `dsharp` binary through `subprocess` and exchanges the
compiled structure in temporary files, and `kbest`, which does the same with
`maxsatz`. Nothing selects those here: there is no compiler field on the wire, and
this adapter does not read one from the request. The direct-child deadline is
not an OS isolation mechanism or a guarantee about a different deployment.
"""

import json
import struct
import sys
from importlib.metadata import PackageNotFoundError, distribution

PROTOCOL = "compute-offload.problog-conjunction/v1"
COMPILER = "sdd"
# The install this adapter was qualified against, checked here and nowhere else.
PINS = {"problog": "2.3.0", "pysdd": "1.0.7", "cython": "3.3.1"}
MAX_FRAME = 1024 * 1024
MAX_PROGRAM = 8192


class Refused(Exception):
    """A non-result. `status` is the host's failure class, `detail` names why."""

    def __init__(self, status, detail):
        super().__init__(detail)
        self.status = status
        self.detail = " ".join(str(detail).split())[:512]


def bits(value):
    return struct.pack(">d", value).hex()


def checked_pins():
    versions = {}
    for name, pin in PINS.items():
        try:
            versions[name] = distribution(name).version
        except PackageNotFoundError:
            raise Refused("unavailable", "%s is not installed" % name)
        if versions[name] != pin:
            raise Refused(
                "unavailable",
                "%s %s is installed, this adapter is qualified against %s"
                % (name, versions[name], pin),
            )
    return versions


def verify(program, latents, assignments):
    """Require the text to be exactly the model the host says it emitted.

    Program and structure arrive separately, so the model ProbLog sees is
    compared with the model that was admitted instead of assumed equal. The
    expected text is rebuilt here from the structure alone: one fact per latent,
    which is why a repeated statement of one proposition cannot reach ProbLog as
    a second observation, and no identifier text, so nothing but indexes and
    numerals can enter the backend.
    """
    if not latents or not assignments:
        raise Refused("indeterminate", "a conjunction needs a latent and an assertion")
    expected = "".join(
        "%s::c%d.\n" % (text, index) for index, text in enumerate(latents)
    ) + "".join(
        "p%d :- c%d.\n" % (index, latent) for index, latent in enumerate(assignments)
    ) + "q :- %s.\nquery(q).\n" % ",".join(
        "p%d" % index for index in range(len(assignments))
    )
    if program != expected:
        raise Refused(
            "indeterminate",
            "the handed text is not the admitted model: %d bytes handed, %d admitted"
            % (len(program), len(expected)),
        )


def assess(request):
    program = request["program"]
    latents = request["latents"]
    assignments = request["assignments"]
    versions = checked_pins()
    admitted = sorted(bits(float(text)) for text in latents)
    if len(program.encode("utf-8")) > MAX_PROGRAM:
        raise Refused("indeterminate", "the admitted model exceeds %d bytes" % MAX_PROGRAM)
    verify(program, latents, assignments)

    from problog import get_evaluatable, get_semiring
    from problog.engine import DefaultEngine
    from problog.program import PrologString

    try:
        engine = DefaultEngine()
        database = engine.prepare(PrologString(program))
        formula = get_evaluatable(COMPILER, semiring=None).create_from(
            database, engine=engine, database=database
        )
        weights = formula.extract_weights(get_semiring("prob")(), None)
        result = formula.evaluate(semiring=get_semiring("prob")())
        variables, nodes = formula.get_manager().varcount, formula.get_manager().count()
    except Exception as error:
        raise Refused("indeterminate", "%s: %s" % (type(error).__name__, error))

    # The backend reads emitted decimals with its own parser, which moves a
    # prior below about 1e-15 or drops it to zero. Comparing the compiled latent
    # weights against the admitted bit patterns refuses such a model instead of
    # letting a silently rounded prior enter it.
    compiled = sorted(bits(float(position)) for position, _ in weights.values())
    if compiled != admitted:
        raise Refused(
            "indeterminate",
            "the backend's weighted latents %s are not the admitted priors %s" % (compiled, admitted),
        )
    if len(result) != 1:
        raise Refused("indeterminate", "one query was asked and %d values came back" % len(result))
    probability = float(next(iter(result.values())))
    # A subnormal has already lost significand bits to underflow; it is not the
    # binary64 value the reply's bit pattern would promise, so it is refused
    # exactly like a flush to zero.
    if not sys.float_info.min <= probability < 1.0:
        raise Refused(
            "indeterminate",
            "the backend returned %r, which is underflow or outside this positive, "
            "non-certain model" % probability,
        )
    return {
        "status": "ok",
        "versions": versions,
        "probability": probability,
        "probability_bits": bits(probability),
        "latents": len(compiled),
        "sdd_variables": int(variables),
        "sdd_nodes": int(nodes),
    }


def main():
    data = sys.stdin.buffer.readline(MAX_FRAME + 2)
    try:
        if not data.endswith(b"\n") or len(data) > MAX_FRAME + 1:
            raise Refused("indeterminate", "missing, truncated or oversized request frame")
        request = json.loads(data)
        if not isinstance(request, dict):
            raise Refused("indeterminate", "a request frame must be a JSON object")
        if request.get("protocol") != PROTOCOL:
            raise Refused("unavailable", "%r is not %r" % (request.get("protocol"), PROTOCOL))
        if set(request) != {"protocol", "program", "latents", "assignments"}:
            raise Refused("indeterminate", "a request takes protocol, program, latents, assignments")
        response = assess(request)
    except Refused as refused:
        response = {"status": refused.status, "detail": refused.detail}
    except (TypeError, ValueError, KeyError) as error:
        # A request whose fields have the wrong shape is a bad frame, not a
        # deployment fault, so it must not read as "unavailable".
        response = {"status": "indeterminate", "detail": "%s: %s" % (type(error).__name__, error)}
    except Exception as error:  # a traceback never becomes a number
        response = {"status": "unavailable", "detail": "%s: %s" % (type(error).__name__, error)}
    sys.stdout.write(json.dumps(dict(response, protocol=PROTOCOL), allow_nan=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
