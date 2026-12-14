# PerpsFun on-chain program

Source of the PerpsFun Solana program, deployed on mainnet at
`PERPF3D21RKKU3sSP7ZRQvQ6a25vwLMvmjpXzSq7wuV` (https://perpsfun.live).

It launches coins on pump.fun and runs vault-backed perps on graduated coins.
The program's upgrade authority and admin is a Squads multisig vault:
`fjRj8xuPHyM5pqUnFe9sEHrt6L4W5AGV2ipDQ9KrBxk`.

- `solana/programs/shong_pump`: the Anchor program (internal crate name `shong_pump`)
- `crates/math`: the pure math it uses (curve, oracle, margin, funding, ledger)

## Verify the deployed program

Needs Docker and [solana-verify](https://github.com/Ellipsis-Labs/solana-verifiable-build).

```
solana-verify build --workspace-path "$PWD/solana" --library-name shong_pump --base-image solanafoundation/solana-verifiable-build:4.4.2 "$PWD"
solana-verify get-executable-hash solana/target/deploy/shong_pump.so
solana-verify get-program-hash -u https://api.mainnet-beta.solana.com PERPF3D21RKKU3sSP7ZRQvQ6a25vwLMvmjpXzSq7wuV
```

The two hashes match once the verifiable build is deployed.
