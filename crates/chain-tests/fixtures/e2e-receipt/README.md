# E2E receipt fixtures

Two transaction bodies. Each body is one pre-Fission v2 bundle. The bytes are opaque to these tests. Do not parse the bundle.

Source: the gateway bundle v2 fixture generator, before the Fission codec. `chunk-262144-seg-64` uses chunk size 262144 and 64 segments. `chunk-32-seg-4` uses chunk size 32 and 4 segments. Each folder has `blob.bin` and `ranges.json`.

Regenerate by replacing these files from that generator. Do not keep these bytes across the Fission codec change.
