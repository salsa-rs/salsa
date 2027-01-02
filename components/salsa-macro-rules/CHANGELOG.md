# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.30.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.29.0...salsa-macro-rules-v0.30.0) - 2027-01-02

### Fixed

- derive SalsaValue for tracked struct handles ([#1590](https://github.com/salsa-rs/salsa/pull/1590))
- keep memo slot lookup in the querying database ([#1587](https://github.com/salsa-rs/salsa/pull/1587))
- [**breaking**] check custom interned IDs for SalsaValue ([#1584](https://github.com/salsa-rs/salsa/pull/1584))
- derive database downcasters from the concrete database type ([#1570](https://github.com/salsa-rs/salsa/pull/1570))
- share cached ingredient indices only across matching layouts ([#1571](https://github.com/salsa-rs/salsa/pull/1571))
- keep mutable database storage inside Salsa ([#1532](https://github.com/salsa-rs/salsa/pull/1532))

### Other

- share tracked method and interned Debug expansions ([#1602](https://github.com/salsa-rs/salsa/pull/1602))
- simplify jar registration and ingredient lookup ([#1586](https://github.com/salsa-rs/salsa/pull/1586))
- narrow the public Salsa plumbing API ([#1581](https://github.com/salsa-rs/salsa/pull/1581))
- bind query and allocation plumbing to one database handle ([#1572](https://github.com/salsa-rs/salsa/pull/1572))
- derive the current revision from the database during memo lookup ([#1554](https://github.com/salsa-rs/salsa/pull/1554))

## [0.29.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.28.7...salsa-macro-rules-v0.29.0) - 2026-12-16

### Added

- support #[repr(packed)] on interned handles ([#1460](https://github.com/salsa-rs/salsa/pull/1460))

### Fixed

- initialize tracked field revisions before allocating a slot ([#1541](https://github.com/salsa-rs/salsa/pull/1541))
- keep interner maps and slots in the same database ([#1535](https://github.com/salsa-rs/salsa/pull/1535))
- keep raw ingredients off tracked query types ([#1529](https://github.com/salsa-rs/salsa/pull/1529))
- [**breaking**] validate retained types in SalsaValue, tracked, and interned macros ([#1519](https://github.com/salsa-rs/salsa/pull/1519))
- [**breaking**] let interned handles inherit Send and Sync from their ID ([#1517](https://github.com/salsa-rs/salsa/pull/1517))
- prevent older Salsa runtimes from picking up incompatible macro rules ([#1499](https://github.com/salsa-rs/salsa/pull/1499))

### Other

- store interner revision histories in fixed-size arrays ([#1531](https://github.com/salsa-rs/salsa/pull/1531))
- move tracked function jar construction out of the macro ([#1530](https://github.com/salsa-rs/salsa/pull/1530))
- share the interned key implementation across tracked queries ([#1527](https://github.com/salsa-rs/salsa/pull/1527))
- generate only the cycle handlers a tracked query supplies ([#1526](https://github.com/salsa-rs/salsa/pull/1526))
- use trait defaults for non-persistent tracked queries ([#1525](https://github.com/salsa-rs/salsa/pull/1525))
- store a shared slice of memo types on each page ([#1500](https://github.com/salsa-rs/salsa/pull/1500))
- skip ingredient lookups when reading input and tracked fields ([#1494](https://github.com/salsa-rs/salsa/pull/1494))
- skip ingredient lookups for identity fields on tracked structs ([#1459](https://github.com/salsa-rs/salsa/pull/1459))
- skip ingredient lookups when reading interned fields ([#1457](https://github.com/salsa-rs/salsa/pull/1457))

## [0.28.7](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.28.6...salsa-macro-rules-v0.28.7) - 2026-11-28

### Added

- add an eviction option for tracked functions ([#1438](https://github.com/salsa-rs/salsa/pull/1438))

### Fixed

- reject nested attachments of different databases at the same address ([#1435](https://github.com/salsa-rs/salsa/pull/1435))

## [0.28.6](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.28.5...salsa-macro-rules-v0.28.6) - 2026-11-22

### Added

- pass the previous provisional value to cycle_initial ([#1353](https://github.com/salsa-rs/salsa/pull/1353))

### Other

- use standard type IDs for supertype leaves ([#1388](https://github.com/salsa-rs/salsa/pull/1388))
- let Rust infer Send and Sync for tracked handles ([#1380](https://github.com/salsa-rs/salsa/pull/1380))

## [0.28.3](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.28.2...salsa-macro-rules-v0.28.3) - 2026-09-18

### Other

- Remove assemble support from interneds ([#1314](https://github.com/salsa-rs/salsa/pull/1314))

## [0.28.2](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.28.1...salsa-macro-rules-v0.28.2) - 2026-08-01

### Other

- clarify ingredient cache safety invariants ([#1270](https://github.com/salsa-rs/salsa/pull/1270))

## [0.28.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.27.2...salsa-macro-rules-v0.28.0) - 2026-07-12

### Added

- replace `Update` with `SalsaValue` and `PartialEq` ([#1217](https://github.com/salsa-rs/salsa/pull/1217))

### Other

- reduce ingredient cache monomorphization ([#1207](https://github.com/salsa-rs/salsa/pull/1207))

## [0.27.1](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.27.0...salsa-macro-rules-v0.27.1) - 2026-06-24

### Fixed

- avoid redundant captures in input setters ([#1144](https://github.com/salsa-rs/salsa/pull/1144))

### Other

- Revamp tracked attribute for methods and impls to better handle lifetimes ([#1111](https://github.com/salsa-rs/salsa/pull/1111))

## [0.26.2](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.26.1...salsa-macro-rules-v0.26.2) - 2026-05-03

### Other

- Do not use `#[allow(non_local_definitions)]` ([#1090](https://github.com/salsa-rs/salsa/pull/1090))
- Detect overlapping supertype variants via leaf type IDs ([#1080](https://github.com/salsa-rs/salsa/pull/1080))

## [0.26.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.25.2...salsa-macro-rules-v0.26.0) - 2026-02-02

### Added

- Allow opt-ing out of LRU at compile time ([#1051](https://github.com/salsa-rs/salsa/pull/1051))

### Fixed

- Do not alias fields of `tracked_struct` `Value`s when updating ([#741](https://github.com/salsa-rs/salsa/pull/741))

### Other

- Remove unnecessary backdate field macros ([#1069](https://github.com/salsa-rs/salsa/pull/1069))
- Remove `ValueWithMetadata` ([#1057](https://github.com/salsa-rs/salsa/pull/1057))
- Implement `Lookup` and `HashEqLike` for `Cow` ([#1054](https://github.com/salsa-rs/salsa/pull/1054))

## [0.25.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.24.0...salsa-macro-rules-v0.25.0) - 2025-12-16

### Other

- Require interned structs' fields to be `Update` ([#1036](https://github.com/salsa-rs/salsa/pull/1036))
- Fully qualify std Result type ([#1025](https://github.com/salsa-rs/salsa/pull/1025))
- pass `Cycle` to the cycle recovery function ([#1028](https://github.com/salsa-rs/salsa/pull/1028))
- Call `cycle_fn` for every iteration ([#1021](https://github.com/salsa-rs/salsa/pull/1021))
- Expose the Input query Id with  cycle_initial ([#1015](https://github.com/salsa-rs/salsa/pull/1015))
- Expose the query ID and the last provisional value to the cycle recovery function ([#1012](https://github.com/salsa-rs/salsa/pull/1012))
- Fix missing license files in published macros/macro-rules crates ([#1009](https://github.com/salsa-rs/salsa/pull/1009))
- Add benchmark for a fixpoint iteration with nested cycles ([#1001](https://github.com/salsa-rs/salsa/pull/1001))

## [0.24.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.23.0...salsa-macro-rules-v0.24.0) - 2025-09-30

### Fixed

- Do not unnecessarily require `Debug` on fields for interned structs ([#951](https://github.com/salsa-rs/salsa/pull/951))
- Fix phantom data usage in salsa structs affecting auto traits ([#932](https://github.com/salsa-rs/salsa/pull/932))

### Other

- refactor `entries` API ([#987](https://github.com/salsa-rs/salsa/pull/987))
- Flatten unserializable query dependencies ([#975](https://github.com/salsa-rs/salsa/pull/975))
- Initial persistent caching prototype ([#967](https://github.com/salsa-rs/salsa/pull/967))
- Add heap size support for salsa structs ([#943](https://github.com/salsa-rs/salsa/pull/943))
- Gate accumulator feature behind a feature flag ([#946](https://github.com/salsa-rs/salsa/pull/946))
- Do manual trait casting ([#922](https://github.com/salsa-rs/salsa/pull/922))
- remove bounds and type checks from `IngredientCache` ([#937](https://github.com/salsa-rs/salsa/pull/937))
- Avoid dynamic dispatch to access memo tables ([#941](https://github.com/salsa-rs/salsa/pull/941))
- Use `inventory` for static ingredient registration ([#934](https://github.com/salsa-rs/salsa/pull/934))

## [0.23.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.22.0...salsa-macro-rules-v0.23.0) - 2025-06-27

### Added

- `Update` derive field overwrite support ([#747](https://github.com/salsa-rs/salsa/pull/747))

### Other

- Emit self ty for query debug name of assoc function queries ([#927](https://github.com/salsa-rs/salsa/pull/927))
- Replace ingredient cache with faster ingredient map ([#921](https://github.com/salsa-rs/salsa/pull/921))
- add option to track heap memory usage of memos ([#925](https://github.com/salsa-rs/salsa/pull/925))
- Hide generated structs of tracked functions from docs via `#[doc(hidden)]` ([#917](https://github.com/salsa-rs/salsa/pull/917))
- add an option to tune interned garbage collection ([#911](https://github.com/salsa-rs/salsa/pull/911))
- Use explicit discriminants for `QueryOriginKind` for better comparisons ([#913](https://github.com/salsa-rs/salsa/pull/913))
- Preserve attributes on interned/tracked struct fields ([#905](https://github.com/salsa-rs/salsa/pull/905))
- Use `Revision` and `Durability` directly in input `Value` ([#902](https://github.com/salsa-rs/salsa/pull/902))
- Allow lifetimes in arguments in tracked fns with >1 parameters ([#880](https://github.com/salsa-rs/salsa/pull/880))
- Replace loom with shuttle ([#876](https://github.com/salsa-rs/salsa/pull/876))

## [0.22.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.21.1...salsa-macro-rules-v0.22.0) - 2025-05-23

### Other

- Allow creation of tracked associated functions (without `self`) ([#859](https://github.com/salsa-rs/salsa/pull/859))
- Remove default `PartialOrd` and `Ord` derives for salsa-structs ([#868](https://github.com/salsa-rs/salsa/pull/868))
- Fix returns(deref | as_ref | as_deref) in tracked methods ([#857](https://github.com/salsa-rs/salsa/pull/857))
- Changed `return_ref` syntax to `returns(as_ref)` and `returns(cloned)` ([#772](https://github.com/salsa-rs/salsa/pull/772))
- Move salsa event system into `Zalsa` ([#849](https://github.com/salsa-rs/salsa/pull/849))
- Add loom support ([#842](https://github.com/salsa-rs/salsa/pull/842))
- Clean up some unsafety ([#830](https://github.com/salsa-rs/salsa/pull/830))

## [0.21.1](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.21.0...salsa-macro-rules-v0.21.1) - 2025-04-30

### Other

- better debug name for interned query arguments ([#837](https://github.com/salsa-rs/salsa/pull/837))

## [0.21.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.20.0...salsa-macro-rules-v0.21.0) - 2025-04-29

### Fixed

- correct debug output for tracked fields ([#826](https://github.com/salsa-rs/salsa/pull/826))
- allow unused lifetimes in tracked_struct expansion ([#824](https://github.com/salsa-rs/salsa/pull/824))

### Other

- Implement a query stack `Backtrace` analog ([#827](https://github.com/salsa-rs/salsa/pull/827))
- Simplify ID conversions ([#822](https://github.com/salsa-rs/salsa/pull/822))
- Remove unnecessary `Array` abstraction ([#821](https://github.com/salsa-rs/salsa/pull/821))
- Add a compile-fail test for a `'static` `!Update` struct ([#820](https://github.com/salsa-rs/salsa/pull/820))
- squelch most clippy warnings in generated code ([#809](https://github.com/salsa-rs/salsa/pull/809))

## [0.20.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.19.0...salsa-macro-rules-v0.20.0) - 2025-04-22

### Added

- Drop `Debug` requirements and flip implementation defaults ([#756](https://github.com/salsa-rs/salsa/pull/756))

### Other

- Reduce memory usage by deduplicating type information ([#803](https://github.com/salsa-rs/salsa/pull/803))
- Inline/Outline more cold and slow paths ([#805](https://github.com/salsa-rs/salsa/pull/805))
- rewrite cycle handling to support fixed-point iteration ([#603](https://github.com/salsa-rs/salsa/pull/603))

## [0.19.0](https://github.com/salsa-rs/salsa/compare/salsa-macro-rules-v0.18.0...salsa-macro-rules-v0.19.0) - 2025-03-10

### Other

- Store view downcaster in function ingredients directly ([#720](https://github.com/salsa-rs/salsa/pull/720))
