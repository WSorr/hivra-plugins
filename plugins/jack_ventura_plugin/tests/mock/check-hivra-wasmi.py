"""Reinvoke recorded mock calls with the native Hivra WASM runtime."""
import argparse
import ctypes
import json
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("ffi_library", type=Path)
parser.add_argument("module", type=Path)
parser.add_argument("trace", type=Path)
args = parser.parse_args()
module = args.module.read_bytes()
library = ctypes.CDLL(str(args.ffi_library.resolve()))
invoke = library.hivra_wasm_invoke_json
free = library.hivra_free_string
last_error = library.hivra_last_error_message
invoke.argtypes = [
    ctypes.c_char_p, ctypes.c_size_t, ctypes.c_char_p, ctypes.c_char_p,
    ctypes.c_size_t, ctypes.POINTER(ctypes.c_void_p),
]
invoke.restype = ctypes.c_int
free.argtypes = [ctypes.c_void_p]
free.restype = None
last_error.restype = ctypes.c_void_p

with args.trace.open() as steps:
    count = 0
    for step in steps:
        call = json.loads(step)
        data = json.dumps(call["input"], separators=(",", ":"), sort_keys=True).encode()
        out = ctypes.c_void_p()
        code = invoke(module, len(module), b"hivra_evaluate_v1", data, len(data), ctypes.byref(out))
        if code:
            error = last_error()
            try:
                detail = ctypes.string_at(error).decode() if error else "Unknown FFI error"
            finally:
                if error:
                    free(error)
            raise RuntimeError(f"Native Hivra call {count + 1} ({call['input']['action']}): {detail}")
        if not out:
            raise RuntimeError("The native runtime returned no output")
        try:
            actual = json.loads(ctypes.string_at(out))
        finally:
            free(out)
        assert actual == call["output"], (count + 1, call["input"]["action"])
        count += 1
assert count > 0
print(f"Native Hivra WASM matched all {count} mock invocations.")
