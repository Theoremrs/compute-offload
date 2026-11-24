"""Shared worker-side JSON lines transport for trusted, isolated engine installs."""

import json
import sys
from contextlib import redirect_stdout
from threading import Lock

_PROTOCOL = 1
_FRAME_BYTES = 1024 * 1024
_MAP_OPERATOR = "semantic_map"


def _send(stream, frame):
    data = json.dumps(frame, ensure_ascii=False, allow_nan=False, separators=(",", ":"))
    if len(data.encode("utf-8")) > _FRAME_BYTES:
        raise ValueError("worker frame exceeds the control message limit")
    stream.write(data + "\n")
    stream.flush()


def _receive():
    data = sys.stdin.buffer.readline(_FRAME_BYTES + 2)
    if not data.endswith(b"\n") or len(data) > _FRAME_BYTES + 1:
        raise ValueError("missing, truncated or oversized host frame")
    frame = json.loads(data)
    if not isinstance(frame, dict):
        raise ValueError("a host frame must be a JSON object")
    return frame


class _Inference:
    def __init__(self, stream):
        self.stream = stream
        self.lock = Lock()
        self.calls = 0
        self.failed = False

    def __call__(self, request, purpose="semantic_work"):
        with self.lock:
            if self.failed:
                raise RuntimeError("host inference is unavailable for this invocation")
            try:
                return self._call(request, purpose)
            except Exception:
                self.failed = True
                raise

    def _call(self, request, purpose):
        self.calls += 1
        call_id = f"call-{self.calls}"
        _send(
            self.stream,
            {"type": "infer", "id": call_id, "purpose": purpose, "request": request},
        )
        reply = _receive()
        if reply.get("type") != "inference_result" or reply.get("id") != call_id:
            raise RuntimeError("mismatched host inference response")
        if reply.get("error") is not None or not isinstance(
            reply.get("response"), dict
        ):
            raise RuntimeError("host inference failed")
        return reply["response"]


def _deny_network(event, _args):
    if event in {
        "socket.connect",
        "socket.getaddrinfo",
        "socket.gethostbyname",
        "socket.gethostbyaddr",
        "socket.sendto",
        "socket.sendmsg",
    }:
        raise RuntimeError("worker network access must use the host inference broker")


def serve(*, backend, revision, library_version, model_limits, execute, operators=("semantic_filter",)):
    """Serve one bounded semantic invocation and correlate all model callbacks.

    ``operators`` is the backend's honest advertisement of the fragments it can
    execute. The host matches its requested operator against this set before
    dispatch, so an unlisted operator is refused as a typed, pre-expenditure
    rejection rather than a protocol mismatch.
    """
    protocol_stream = sys.stdout
    operators = list(operators)
    sys.addaudithook(_deny_network)
    with redirect_stdout(sys.stderr):
        _send(
            protocol_stream,
            {
                "type": "hello",
                "protocol": _PROTOCOL,
                "backend": backend,
                "backend_version": revision,
                "adapter_version": "1",
                "library_version": library_version(),
                "operators": operators,
                "min_models": model_limits[0],
                "max_models": model_limits[1],
            },
        )
        run = _receive()
        invocation = run["invocation"]
        infer = _Inference(protocol_stream)
        try:
            if (
                run.get("type") != "run"
                or run.get("protocol") != _PROTOCOL
                or run.get("operator") not in operators
            ):
                raise ValueError("unsupported worker request")
            payload, details = execute(run, infer)
            if infer.failed:
                raise RuntimeError("inference failed during engine execution")
            # A filter selects rows, so it reports kept IDs and the host copies
            # values from its own materialization. A map produces new text, so
            # the worker must report the value itself. The frame shape follows
            # the operator, which the host already matched before dispatch.
            if run["operator"] == _MAP_OPERATOR:
                frame = {"type": "mapped", "invocation": invocation, "mappings": payload}
            else:
                frame = {"type": "result", "invocation": invocation, "kept_ids": payload}
            frame["details"] = details
            _send(protocol_stream, frame)
        except Exception as error:
            _send(
                protocol_stream,
                {
                    "type": "failed",
                    "invocation": invocation,
                    "reason": f"{type(error).__name__}: {str(error)[:512]}",
                },
            )
