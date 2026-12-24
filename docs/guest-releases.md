# Reth stateless validator releases

The Reth guest accepts the execution-specs `statelessInputBytes` payload
unchanged and writes the corresponding `statelessOutputBytes`. It is released
for OpenVM, Pico, SP1, and ZisK under these names:

```text
stateless-validator-reth-openvm-v2.1.0-preview.elf
stateless-validator-reth-pico-v3.1.5.elf
stateless-validator-reth-sp1-v6.9.0.elf
stateless-validator-reth-zisk-v1.4.0-alpha.elf
```

Each ELF has a verification key with the same basename and a `.vk` extension.
Releases also contain `SHA256SUMS` and GitHub artifact attestations.

## Build

The build scripts use digest-pinned ERE v0.20.4 compiler and server images:

```bash
scripts/guests/build.sh openvm output
scripts/guests/build.sh pico output
scripts/guests/build.sh sp1 output
scripts/guests/build.sh zisk output
```

The four guest packages are independent Cargo workspaces with committed
lockfiles. A build fails if its lockfile changes or if the compiler does not
produce a non-empty ELF and verification key.

Manual workflow runs build and smoke-test all four artifacts without write
permissions. Pushing a `reth-guest-v*` tag runs the same matrix, creates
checksums, attests the artifacts, and creates a GitHub release after every
build and smoke test succeeds.

## Memory

A valid block can allocate more memory in total than a guest has. OpenVM and
ZisK provide 512 MiB, and their default allocators never free any of it. Both
guests therefore use `crates/guest-heap`, which reuses freed memory of 256 bytes
and more. The other allocators of OpenVM and ZisK reuse smaller pieces as well,
but with them, a normal block costs 13% to 18% more on ZisK and 3 to 14 times as
much on OpenVM. SP1's allocator frees memory. Pico's doesn't, but has about
2 GB.

The smoke test runs two blocks that need this:

- `guest-smoke-memory.json`: each of its 22 transactions calls a contract that
  writes to its memory at `0x10000` and calls itself as long as more than 20,480
  gas is left. The block uses 60 million gas, and the guest allocates 800 MB in
  total.
- `guest-smoke-fragmentation.json`: a contract calls itself as long as it can,
  and each call keeps return data of the same size until it ends. This is
  repeated with 60 sizes, so that the guest runs out of memory unless it merges
  adjacent freed pieces. The block uses 100 million gas, and the guest allocates
  660 MB in total.

No allocator helps if a block needs too much memory at the same time, for
example if it calls thousands of contracts with 24 KiB of code each. 6,500 of
them (17 million gas) are too many for OpenVM, and 10,000 (27 million gas) are
too many for ZisK.

## Verify

After downloading a release, verify checksums and GitHub's signed provenance:

```bash
sha256sum --check SHA256SUMS
gh attestation verify stateless-validator-reth-sp1-v6.9.0.elf \
  --repo paradigmxyz/stateless
```

ERE consumers should download and republish these exact ELF and VK bytes rather
than rebuilding them in `ere-guests`.
