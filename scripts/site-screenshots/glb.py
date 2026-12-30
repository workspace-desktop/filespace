"""Writes a mesh as binary glTF."""

import json, struct
import numpy as np


def save(path, points, faces):
    """`faces` has the numbers of three or more points each. The normals are smooth."""
    v = np.array(points, np.float32)
    f = [[i[0], i[k], i[k + 1]] for i in faces for k in range(1, len(i) - 1)]
    f = np.array(f, np.uint32)
    n = np.zeros_like(v)
    face = np.cross(v[f[:, 1]] - v[f[:, 0]], v[f[:, 2]] - v[f[:, 0]])
    for k in range(3):
        np.add.at(n, f[:, k], face)
    n = (n / np.linalg.norm(n, axis=1, keepdims=True)).astype(np.float32)
    parts = [v.tobytes(), n.tobytes(), f.astype(np.uint32).tobytes()]
    at = np.cumsum([0] + [len(p) for p in parts])
    data = b"".join(parts)
    doc = {
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "name": "knot"}],
        "meshes": [
            {"primitives": [{"attributes": {"POSITION": 0, "NORMAL": 1}, "indices": 2}]}
        ],
        "buffers": [{"byteLength": len(data)}],
        "bufferViews": [
            {"buffer": 0, "byteOffset": int(at[i]), "byteLength": len(parts[i])}
            for i in range(3)
        ],
        "accessors": [
            {
                "bufferView": 0,
                "componentType": 5126,
                "count": len(v),
                "type": "VEC3",
                "min": v.min(0).tolist(),
                "max": v.max(0).tolist(),
            },
            {"bufferView": 1, "componentType": 5126, "count": len(n), "type": "VEC3"},
            {"bufferView": 2, "componentType": 5125, "count": f.size, "type": "SCALAR"},
        ],
    }
    text = json.dumps(doc, separators=(",", ":")).encode()
    text += b" " * (-len(text) % 4)
    with open(path, "wb") as file:
        file.write(struct.pack("<4sII", b"glTF", 2, 28 + len(text) + len(data)))
        file.write(struct.pack("<I4s", len(text), b"JSON") + text)
        file.write(struct.pack("<I4s", len(data), b"BIN\0") + data)
