# Router API values keep the exact GQL scalar type

The Candid wire (`IcWireValue` in `gleaph-gql-ic-wire`), the prepared-query manifest and codegen preserve every GQL scalar variant (`Int8` to `Int256`, `Uint8` to `Uint256`, `Float16` to `Float256`, `Decimal`) instead of widening narrow types to 64 bits or passing wide ones as opaque binary. Generated clients must describe parameters and result columns faithfully, so types without a Candid primitive get explicit encodings: `Float16` as its raw `u16` bits (keeping NaN payloads, signed zero and subnormals), `Float128`/`Float256` and `Int256`/`Uint256` as fixed little-endian bytes, and `Decimal` as its 16-byte packed form.

## Considered Options

- Widen on the wire and keep exact types only in the manifest: the schema and the runtime responses would disagree.
- `ValueBinary` for `Float128`/`Float256`: indistinguishable from any opaque value.
- Normalize everything to the largest native type: loses schema information and type safety.

## Consequences

- Languages without a native type use SDK/CDK runtime wrappers (`GqlFloat16`, `GqlInt256`, `GqlDecimal`, ...); generated code never substitutes a wider native type.
