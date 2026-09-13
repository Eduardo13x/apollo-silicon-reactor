#!/usr/bin/env python3
"""Extract a real, feed-forward right mushroom-body pathway; no invented edges.

Requires pyarrow==21.0.0. Downloads are deliberately separate from extraction.
Use the public v1.0 Feather files linked by https://male-cns.janelia.org/download/.
"""
import argparse
import hashlib
import json
from pathlib import Path

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.feather as feather

BASE = "https://storage.googleapis.com/flyem-male-cns/v1.0/connectome-data/flat-connectome/"


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def extract(annotations, weights, output):
    table = feather.read_table(annotations, columns=["bodyId", "class", "type", "somaSide"])
    selected = {row["bodyId"]: row for row in table.to_pylist()
                if row["somaSide"] == "R" and row["class"] in ("ALPN", "Kenyon_Cell", "MBON")}
    ids = {kind: pa.array(sorted(key for key, row in selected.items() if row["class"] == kind))
           for kind in ("ALPN", "Kenyon_Cell", "MBON")}
    edges = [{}, {}]
    with pa.memory_map(str(weights)) as stream:
        reader = pa.ipc.open_file(stream)
        if reader.schema.names != ["body_pre", "body_post", "weight"]:
            raise ValueError("unexpected connectivity schema")
        for n in range(reader.num_record_batches):
            batch = reader.get_batch(n)
            pre, post = batch.column(0), batch.column(1)
            for lane, (source, target) in enumerate((("ALPN", "Kenyon_Cell"), ("Kenyon_Cell", "MBON"))):
                mask = pc.and_(pc.is_in(pre, value_set=ids[source]), pc.is_in(post, value_set=ids[target]))
                for row in batch.filter(mask).to_pylist():
                    key = (row["body_pre"], row["body_post"])
                    if row["weight"] <= 0 or key in edges[lane]:
                        raise ValueError("invalid or duplicated connection")
                    edges[lane][key] = row["weight"]
    # Keep only complete measured ALPN -> KC -> MBON paths, no arbitrary top-N.
    kcs = {post for pre, post in edges[0]} & {pre for pre, post in edges[1]}
    edges[0] = {key: weight for key, weight in edges[0].items() if key[1] in kcs}
    edges[1] = {key: weight for key, weight in edges[1].items() if key[0] in kcs}
    groups = [sorted({pre for pre, post in edges[0]}), sorted(kcs),
              sorted({post for pre, post in edges[1]})]
    indexes = [{body: index for index, body in enumerate(group)} for group in groups]
    data = {
        "schema": 1, "dataset": "male-cns:v1.0", "side": "R",
        "selection": "ALPN -> Kenyon_Cell -> MBON; complete measured feed-forward paths only",
        "source_page": "https://male-cns.janelia.org/download/",
        "license": "CC-BY-4.0", "attribution": "MaleCNS: FlyEM/HHMI Janelia, Cambridge, MRC LMB, Google Research",
        "sources": [
            {"url": BASE + "body-annotations-male-cns-v1.0-minconf-0.5.feather", "sha256": sha(annotations)},
            {"url": BASE + "connectome-weights-male-cns-v1.0-minconf-0.5.feather", "sha256": sha(weights)},
        ],
        "pn": groups[0], "kc": groups[1], "mbon": groups[2],
        "node_types": [[selected[body]["type"] for body in group] for group in groups],
        "pn_kc": [[indexes[0][pre], indexes[1][post], weight] for (pre, post), weight in sorted(edges[0].items())],
        "kc_mbon": [[indexes[1][pre], indexes[2][post], weight] for (pre, post), weight in sorted(edges[1].items())],
    }
    if not all(groups) or not all(edges):
        raise ValueError("empty circuit")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(data, separators=(",", ":")) + "\n")
    print(json.dumps({"neurons": [len(g) for g in groups], "edges": [len(e) for e in edges],
                      "bytes": output.stat().st_size, "sha256": sha(output)}, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("annotations", type=Path)
    parser.add_argument("weights", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    extract(args.annotations, args.weights, args.output)
