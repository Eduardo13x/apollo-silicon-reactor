# MaleCNS right mushroom-body pathway

`malecns-right-mb-v1.json` is derived from the **MaleCNS v1.0** dataset:
https://male-cns.janelia.org/download/

Attribution: FlyEM (HHMI Janelia), University of Cambridge Department of Zoology,
MRC Laboratory of Molecular Biology, and Google Research.

Dataset license: **Creative Commons Attribution 4.0 International**:
https://creativecommons.org/licenses/by/4.0/

This adaptation is not endorsed by those institutions.

## Changes from the source

Selected `somaSide == R` and annotated classes `ALPN`, `Kenyon_Cell`, `MBON`.
Retained only measured ALPN -> Kenyon and Kenyon -> MBON edges on complete paths.
Excluded all other circuits, recurrent edges, modulators, opposite-side cells,
morphology and EM imagery. Replaced body IDs in edge tuples with indices into
sorted body-ID lists. **The third entry remains the original synapse count.**

155 ALPN + 1,912 Kenyon + 45 MBON = 2,112 neurons.
11,062 ALPN/Kenyon + 22,534 Kenyon/MBON = 33,596 connections.

Both public source URLs and their SHA-256 hashes are recorded in the JSON.
The deterministic extractor is `scripts/extract_malecns.py`; it requires
`pyarrow==21.0.0`. The generated JSON SHA-256 is:
`23b3a0922ebf966715988b1cd0c7f2c94aa97c0349d9edf5f2846452eed37180`.

## Model assumptions (not biological measurements)

Apollo's telemetry-to-ALPN ON/OFF encoding is artificial. Incoming synapse
counts are normalized into engineering propagation weights; they are not
measured electrical synaptic strengths. Mean population subtraction at the
Kenyon layer approximates inhibition. Eight MBON winners feed a trainable
readout. Dynamics, learned readout weights and task semantics are not supplied
by Janelia. This is a connectome-constrained feed-forward model of a real
subcircuit, not the complete fly, consciousness, or a faithful neural emulator.

Only the readout learns. The biological graph remains fixed and auditable.
