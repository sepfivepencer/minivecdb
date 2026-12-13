# Vector search with HNSW

Hierarchical Navigable Small World graphs find approximate nearest
neighbors in about logarithmic time. Each vector is a node; upper layers
are sparse express lanes and layer zero holds every node.

## Search

A query starts at the entry point on the top layer, greedily walks to
the closest neighbor, then drops a layer. On layer zero it keeps a
candidate list of size ef. A bigger ef means higher recall and slower
queries.

## Parameters

M is the number of links per node (32 on layer zero). efConstruction
controls how carefully neighbors are chosen while building. Our recall@10
at ef=64 was 0.985, the same as hnswlib.
