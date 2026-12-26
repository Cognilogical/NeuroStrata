# M5.3 populated move: a move may land in a module that already holds items

Issue #886, parent #858. Owner decision of 2026-12-25. Rules in
`scripts/verify-store-move.py`, their mirror in `scripts/move-store-items.py`, fixture tests for
both, and no file of the store moved.

Numbers are measured on this branch with the scanner the gate uses
(`_scan_root_with_tokens`); no compiler ran.

The principle this document keeps returning to: **when the gate cannot prove that the move left
behaviour alone, it refuses, and the refusal is written down here.** Every rule below marks which
side of that line it sits on, and section 8 lists what is still unproven.

## 1. Problem

Rule 5 of the gate said a moved item lands in a module that **held no items at base**. Both
scripts refused the case: the gate with `populated module`, the mover with `populated target
module` and then `target file exists`. Both were right for M2 and M3, whose destinations were
new files.

M5.3 is different. Every destination it needs already exists and already holds items:

| Module                            | Items at base |
| --------------------------------- | ------------- |
| `store::ladybug` (root)           | 389           |
| `store::ladybug::files`           | 68            |
| `store::ladybug::wal_recovery`    | 68            |
| `store::ladybug::identity`        | 61            |
| `store::ladybug::search`          | 59            |
| `store::ladybug::turn`            | 45            |
| `store::ladybug::lexical`         | 26            |
| `store::ladybug::fault_injection` | 13            |

So the work is not the one line of policy. Lifting the refusal exposes the moved text to the
destination's names, its imports, its `impl` blocks and its file order, and a gate that compared
items alone would report all of those as unchanged. Section 3 is what it checks instead.

## 2. Scope and non-goals

| In                                                                         | Out                                                                |
| -------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| Rule 5 rewritten as the list in section 3                                  | Any committed M5.3 move, map, delta or visibility file             |
| The mirror in the mover, so M5.3 can be performed by the tool              | `--enforce` wiring, the root budget, the byte rule                 |
| Fixtures: an accepted case and a refusal per risk, per rule, in both files | Line limits, the layout guard's own rules                          |
| The mover keeping a destination file's own lines, comments included        | The mover targeting `src/store/ladybug.rs` itself (defect 5 below) |

Defect 5, recorded and not fixed: `move-store-items.py` cannot target the store root file.
`TARGET_FILE` accepts only `src/store/ladybug/**/*.rs`, so `"file": "src/store/ladybug.rs"` is
refused with `'file' must name a file under src/store/ladybug/`. Moving an item _into the root_
(the shape M2/M3 moved items _out of_) is therefore a hand-written map today. Fixing it means the
mover has to place a block among 389 residents rather than append, which is the same placement
question section 8 refuses for every other destination; it is out of scope for this change.

## 3. The rule

Rule 5 becomes: **a move lands where it can be proved harmless.** Every item the destination held
at base is still conserved by rules 1, 2 and 11 — nothing new there, a resident is a base item
like any other — and the destination adds the checks below. Each names the helper that carries it.

1. **Conservation covers the residents.** Rules 1 and 2 see a resident whether or not anything
   moves in; no new code. **Rule 11** compares a resident's `pub` records with its own base
   records, so an unlisted widening or narrowing of a resident, of the moved item, or of the
   destination's own `mod` declaration fails. No new code.
2. **A name keeps its meaning** — `_shadow_failures`, with `_references` for the names a body
   reads and `_Scope` for what each module binds. For every name a moved item reads, the target
   it binds to in the destination must be the target it bound to in the module it left:
   - a target is a path from the crate root, so `use super::Alpha;` in a child and `struct Alpha`
     in the root agree, and a resident `fn limit` and the root's own `fn limit` do not;
   - a base binding follows the move map, so a block that reads a sibling which moved with it
     still reads it;
   - a destination binding that names the source module's own name (`use super::SEARCH_PAUSE;`
     for a name the root declares) is the same binding;
   - a glob in the destination is followed one level, so `use super::other::*;` that brings a
     different `limit` in is refused;
   - **refused**: a resident item of that name (`fn`, `const`, `static`, `type`, `struct`,
     `enum`, `union`, `trait`, `mod`, `macro_rules`), a `use` leaf, a glob, or **an item the move
     itself brings in**. The destination is read with everything in it, so a moved `fn limit`
     beside a moved body that calls `limit()` is a rebind, and so is a moved `use super::helper;`
     read from another module;
   - **accepted**: a destination that binds the name to nothing, when every glob in it is one the
     gate can read. A name that stops resolving is a compile error, not a silent change, but that
     reading needs the destination's bindings to be known: `use proptest::prelude::*;` may supply
     the name, and then the destination does bind it and the gate cannot say to what
     (`_Scope.opaque_globs`). Section 8 says where that leaves the rule.
   - a **`use` item's own head travels with it** (`_use_reference_paths`). A brace group keeps the
     segments written before it, so `use super::{helper};` read from `area::deep` names
     `store::ladybug::area::helper` and not the bare `helper` of `area::deep`; the leaf alone made
     a moved braced import look like it still named what it named.
   - the head of a path is **resolved, not dropped** (`_reference_paths`, `_resolved_module`).
     `super::Top` is read in the parent module, so it is `store::Top` where a root block wrote it
     and the root's own `Top` once the block lands in a child; comparing the leaf alone reads both
     as `Top` and passes. The head is resolved against the source module's parent at base and the
     destination's parent at head, segment by segment so `super::super::` counts twice, and for a
     `use` item as well as a call. A parent **outside the scanned tree** is refused rather than
     assumed equal, because the gate can read no name it holds (`_in_store`).
   - a moved `use` may not point a **glob** at another module (`_glob_failures`): `use super::*;`
     names the parent, and the names it brings in are another set once the line moves. A glob a
     slice _adds_ to a module it creates is how that module gets the names the block had, and
     stays allowed.
   - a moved item may not take a name a **resident `use`** binds, and a moved `use` may not arrive
     on a name the module declares (`_resident_name_failures`, `_name_clash`): those are one name
     bound twice (E0255). The one way through is the recorded removal of that redundant import,
     rule 9. Two declared items of one name clash when they share a namespace — types, traits and
     modules on one side, functions, constants, statics and a **struct's constructor** on the
     other — so `struct Limit;` and `struct Limit(u32);` both clash with a `fn Limit`, and a
     **braced** `struct Limit { .. }` names a type and nothing else, so it does not
     (`_namespaces`, `_binds_constructor`).
   - a name is a **local** only where the item really binds one (`_local_names`). A `|` opens a
     closure's parameter list only when nothing an operand could end with stands before it and a
     closing `|` follows it (`_opens_closure`), so `(v & 0xFF) | MASK` is an operator and `MASK`
     is still read. A **declaration inside an item is a body name** only where it is one
     (`_declared_names`, `_associated_bodies`): a nested `fn` in a body shadows the module scope,
     an `impl`'s or a `trait`'s associated item does not, so `impl Speed { fn limit(&self) {
limit() } }` still reads the free `limit`.
3. **A trait the destination imports** — `_trait_failures`. An import in the destination whose
   target was not in scope where the block was is refused when a moved item into that destination
   calls a method or uses `?`, which are the only two syntaxes a trait in scope can change (a
   field, an operator and a `?`-free body resolve the same with or without an import). An import
   whose **target** the source module already bound — as an item or as a `use`, under any name
   (`_Scope.bound_targets`) — is the same trait in scope and is accepted: a trait is in scope
   whatever name it is imported under, so `use super::Counter as _;` and `use super::Counter as
Weather;` change nothing, while a renamed import of another module's `Counter` does. A name
   the import binds is rule 2's business and skipped here. A name the tree declares as something
   other than a trait, or a macro invocation declares, is not a trait import; a name it does not
   declare at all is treated as one. The **resolved target** decides, not the leaf (`_possible_trait`):
   `use std::io::Write;` stays a trait import even when the root declares a `fn Write`, because a
   `fn Write` is not `std::io::Write`.
4. **No two blocks claim one name or one method** — `_collision_failures`, `_impl_failures`,
   `_claimed_name_failures`. Two moved items may not bind one name in one module; a moved `impl`
   may not define a method that a resident `impl` of the same type and the same trait already
   defines; an added `use` may not bind a name a resident item declares (E0255). A moved `use`
   item binds a name without declaring one, so `_collision_failures` reads what two moved items
   _bind_: two moved imports of one name are E0252, and a moved import beside a moved item of
   that name is E0255.
   Two `impl Trait for T` blocks in one module are refused whatever their methods are — a trait is
   implemented for a type once in a crate (E0119), so the type and the trait decide and the method
   lists cannot make them one block. Method overlap stays the test for inherent `impl`s, whose
   methods may be split across modules.
5. **A `macro_rules!` lands ahead of its users** — `_order_failures`, and `_populated_failures`
   for the populated case. In any destination file, new or populated, a moved `macro_rules!` that
   lands after an item of its own module which expands it is refused; into a module that held
   items at base it is refused outright, because its scope also depends on where its _users_ are
   and that is more than one file can show.
6. **A move-map entry has to move the item** — `_rename_failures`. An entry whose target keeps
   the item's module is refused for every kind (`in place`): a private rename is not a move, and
   a renumbered resident of a populated destination is indistinguishable from a moved one. The
   one exception is a macro call, whose key tail is decided by its neighbours.
7. **A macro call's key tail is not identity** — `_macro_renumbers`. `_finalize_macro_calls`
   appends a discriminator and an ordinal to every call whose module holds more than one call of
   the same macro, so a resident call's key moves when a neighbour arrives or leaves. The gate
   pairs an unresolved base call with an unclaimed current call by the path up to the bang and
   the hash, so a legitimate move passes and an edited call still fails as `missing item` plus
   `unlisted item`. This is the shape the retained M2a marker records.
8. **Rules 7 to 9 still hold at a populated destination**: it is declared by a `mod x;` that
   loads a file, a _new_ declaration carries no attributes and no visibility, and rule 9 compares
   the source module's gate with the destination's.
9. **A redundant import goes with the move** — `_redundant_import`, `_use_renumbers`. About fifty
   root items are imported by name in the area files (`use super::row_flag_true;` in `search.rs`
   is one), and a block that carries one of those names in cannot land beside the import: the two
   are one name bound twice. The gate therefore accepts the recorded **removal of exactly that
   import** — one `use` that binds one name, the moved item's, at the path the item had — and only
   in a populated **production** module, where the move is what makes it redundant. Every other
   removal keeps the rules it had (a test-only module that is emptied), and a removal of an import
   the move does not explain is still refused.
   Removing one `use` renumbers every later one in the module, whose text does not change, so the
   gate pairs each base `use` with the current one of the same text and reads the pair as
   conserved rather than renumbered. A `use` a slice inserts ahead of a resident one is still
   `renumbered item`; the mover appends, which is what keeps that true.

## 4. Risks, decisions, tests

One accepted case and one refusal per risk. `scripts/test_verify_store_move_populated.py` holds
`PopulatedTest`, `NameTest`, `CollisionTest`, `MacroCallTest`, `RenameTest` and `OrderTest`;
`scripts/test_verify_store_move.py` keeps `GateTest`, `RemovalTest`, `RealTreeTest` and
`CiModeTest` and shares `GateCase` with the new file. The `MoveTest.` and `RefusalTest.` names are
in `scripts/test_move_store_items.py`.

| Risk                                                           | Decision                                                                                                                                                                                | Test                                                                                                                                                                                                                                                           |
| -------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The rule itself                                                | Accepted: a root `fn` moves into a module that holds a resident struct; both conserved, no `changes` entry                                                                              | `PopulatedTest.test_move_into_a_populated_module_is_conserved`                                                                                                                                                                                                 |
| Residents keep keys and hashes                                 | Accepted, and asserted against the two inventories                                                                                                                                      | `PopulatedTest.test_resident_items_keep_their_keys`                                                                                                                                                                                                            |
| An ordinal-keyed resident renumbered                           | Refused: `import#1 -> import#2` inside one module with the text conserved is `renumbered item`                                                                                          | `PopulatedTest.test_renumbered_resident_use_is_refused`, `RenameTest.test_an_in_place_rename_of_a_private_item_is_refused`                                                                                                                                     |
| …and through the mover                                         | Accepted: the import the destination needs is appended, so the resident `use` keeps ordinal #1 and the new one is #2                                                                    | `MoveTest.test_appends_into_an_existing_destination`                                                                                                                                                                                                           |
| A name the destination binds to something else                 | Refused `name shadowed`, one fixture per binding kind: `fn`, `const`, `static`, `type`, `struct`, `enum`, `use` leaf, glob                                                              | `NameTest.test_a_destination_{function,const,static,type_alias,struct,enum,import}_of_the_same_name_fails`, `NameTest.test_a_name_a_destination_glob_adds_fails`                                                                                               |
| A path head that names another module after the move           | Refused `name shadowed` naming the resolved head, and a `super` chain counts twice                                                                                                      | `QualifiedTest.test_a_read_through_super_that_lands_beside_the_parents_own_name_fails`, `QualifiedTest.test_a_read_through_two_supers_that_lands_under_another_parent_fails`, `QualifiedTest.test_a_moved_import_whose_head_changes_target_fails`              |
| …the same head at both ends, or a head outside the tree        | Accepted when the head resolves to one target; refused when it resolves to a module the gate cannot read                                                                                | `QualifiedTest.test_a_read_through_super_that_keeps_its_target_passes`, `QualifiedTest.test_a_moved_import_whose_head_keeps_its_target_passes`                                                                                                                 |
| A moved `use` whose glob names another module                  | Refused `import target`                                                                                                                                                                 | `QualifiedTest.test_a_moved_glob_that_names_another_module_fails`                                                                                                                                                                                              |
| A moved item beside a resident item of one namespace name      | Refused `name collision`; a **braced** `struct` beside a function of its name is not refused, because it binds no value, while a unit or tuple `struct` is refused because it binds one | `CollisionTest.test_a_moved_item_beside_a_resident_item_of_one_name_fails`, `CollisionTest.test_a_moved_item_beside_a_resident_{unit,tuple}_struct_of_one_name_fails`, `CollisionTest.test_a_moved_item_beside_a_resident_braced_struct_passes`                |
| A moved item whose name a resident `use` already binds         | Refused `name collision` (E0255); accepted with that import's recorded removal                                                                                                          | `ResidentImportTest.test_a_moved_item_whose_name_a_resident_import_binds_fails`, `ResidentImportTest.test_the_removal_of_the_redundant_import_lets_the_move_through`                                                                                           |
| The `use` ordinals after such a removal                        | Accepted: `use std::fmt;` is `import#2` at base and `import#1` at head, text unchanged                                                                                                  | `ResidentImportTest.test_the_uses_after_a_redundant_import_removal_keep_their_text`, `MoveTest.test_a_redundant_import_in_the_destination_is_removed_and_recorded`                                                                                             |
| Any other `use` removal in a production module                 | Still refused `not test-only`, with or without a move                                                                                                                                   | `ResidentImportTest.test_a_removal_of_an_import_the_move_does_not_make_redundant_fails`, `ResidentImportTest.test_a_use_a_moved_item_does_not_explain_is_still_refused_in_production`                                                                          |
| A moved `use` arriving on a name the module declares           | Refused by the shadow rule                                                                                                                                                              | `ResidentImportTest.test_a_moved_import_whose_name_a_resident_item_declares_fails`                                                                                                                                                                             |
| A name only the source module binds                            | Accepted: the rule refuses a different target, not a missing one                                                                                                                        | `NameTest.test_a_name_the_destination_does_not_bind_passes`                                                                                                                                                                                                    |
| A moved sibling the body reads                                 | Accepted: the base binding follows the move map                                                                                                                                         | `NameTest.test_a_name_bound_to_a_moved_sibling_passes`                                                                                                                                                                                                         |
| A trait the destination imports and the source did not         | Refused `trait import` when the moved body calls a method or uses `?`                                                                                                                   | `NameTest.test_a_trait_the_destination_imports_and_the_source_did_not_fails`                                                                                                                                                                                   |
| …the same trait already in scope, or a body no trait can reach | Accepted                                                                                                                                                                                | `NameTest.test_a_trait_already_in_scope_where_the_block_was_passes`, `NameTest.test_a_harmless_trait_import_passes`                                                                                                                                            |
| A trait import bound by another name, or as `as _`             | Accepted when its target was in scope where the block was; refused when it is another module's trait                                                                                    | `NameTest.test_a_trait_import_renamed_as_underscore_where_the_source_bound_it_passes`, `NameTest.test_a_trait_import_renamed_to_another_name_where_the_source_bound_it_passes`, `NameTest.test_a_trait_import_renamed_as_underscore_from_another_module_fails` |
| An `impl` beside a resident `impl` with an overlapping method  | Refused `impl collision`; accepted when the method lists do not overlap                                                                                                                 | `CollisionTest.test_an_impl_beside_a_resident_impl_with_an_overlapping_method_fails`, `CollisionTest.test_an_impl_beside_a_resident_impl_with_other_methods_passes`                                                                                            |
| A second `impl Trait for T` in one module                      | Refused `impl collision` whatever the method lists; accepted beside an `impl` of another trait                                                                                          | `CollisionTest.test_a_second_trait_impl_of_one_type_in_one_module_fails`, `CollisionTest.test_a_trait_impl_beside_an_impl_of_another_trait_passes`                                                                                                             |
| An added `use` colliding with a resident name                  | Refused `name collision` (E0255)                                                                                                                                                        | `CollisionTest.test_an_added_import_that_collides_with_a_resident_name_fails`                                                                                                                                                                                  |
| Two imports of one name in one module                          | Refused `name collision` (E0252)                                                                                                                                                        | `CollisionTest.test_two_imports_of_one_name_in_one_module_fail`                                                                                                                                                                                                |
| Two moved items of one name in one destination                 | Refused `name collision`                                                                                                                                                                | `CollisionTest.test_two_moved_items_of_one_name_in_one_destination_fail`                                                                                                                                                                                       |
| A second macro call arriving in a module                       | Accepted: the resident's key is renumbered, its text is not                                                                                                                             | `MacroCallTest.test_moving_a_second_call_into_a_module_passes`                                                                                                                                                                                                 |
| …with the resident's call edited                               | Still refused: no pairing, so `missing item`                                                                                                                                            | `MacroCallTest.test_a_changed_call_beside_a_new_one_fails`                                                                                                                                                                                                     |
| A call that keeps its module when a neighbour leaves           | Accepted, and it is not counted as a move                                                                                                                                               | `MacroCallTest.test_a_renumbered_call_that_stays_put_is_not_a_move`                                                                                                                                                                                            |
| A `macro_rules!` that lands after its user, in a new file      | Refused `macro ordering`; accepted when it lands first                                                                                                                                  | `OrderTest.test_a_definition_that_lands_after_its_user_fails`, `OrderTest.test_a_definition_that_lands_before_its_user_passes`                                                                                                                                 |
| …into a populated destination                                  | Refused outright by the mover too                                                                                                                                                       | `PopulatedTest.test_macro_rules_into_a_populated_module_fails`, `RefusalTest.test_macro_rules_into_a_populated_destination_is_refused`                                                                                                                         |
| Name or key collision                                          | Refused: a moved `use` claimed at an ordinal the base tree holds is `name collision`; a moved `fn` whose name a resident already has is `duplicate item key` from the scanner           | `PopulatedTest.test_moved_item_may_not_take_a_base_key`, `RefusalTest.test_name_collision_in_a_populated_destination_is_refused`                                                                                                                               |
| Destination gated where the source is not                      | Refused by rule 9                                                                                                                                                                       | `PopulatedTest.test_populated_cfg_gated_destination_fails`                                                                                                                                                                                                     |
| Visibility of the moved item or of a resident                  | Unchanged rule 11: an unlisted widening fails, a listed one passes                                                                                                                      | `PopulatedTest.test_{unlisted,listed}_widening_of_a_moved_item_{fails,passes}`, `PopulatedTest.test_{unlisted,listed}_resident_widening_{fails,passes}`                                                                                                        |
| A private resident becoming reachable                          | Refused when unlisted: `pub(crate) mod child;` over a base `mod child;` is a `pub` group the base lacks                                                                                 | `PopulatedTest.test_populated_destination_declaration_widening_needs_an_entry`, `PopulatedTest.test_listed_destination_declaration_widening_passes`                                                                                                            |
| A `use` line the destination needs                             | Accepted as an addition, appended so no ordinal moves                                                                                                                                   | `PopulatedTest.test_needed_import_into_a_populated_module_passes`                                                                                                                                                                                              |
| A glob the destination would gain                              | Refused: `use super::*;` is allowed only in a module the slice creates                                                                                                                  | `PopulatedTest.test_glob_into_a_populated_module_fails`, `RefusalTest.test_glob_import_into_a_populated_destination_is_refused`                                                                                                                                |
| An `impl` beside an identical header                           | Accepted when the method lists differ — the key is header plus method list                                                                                                              | `PopulatedTest.test_impl_beside_an_identical_header_is_conserved`; refused as `duplicate item key` beside an identical block: `PopulatedTest.test_impl_beside_an_identical_impl_fails`                                                                         |
| An existing target file the base tree never loads              | Still refused, so a slice cannot make dead code live by declaring it                                                                                                                    | `RefusalTest.test_existing_target_file_is_refused`                                                                                                                                                                                                             |
| A target file that holds only comments                         | Accepted: the slice is appended, the file's own lines stay                                                                                                                              | `MoveTest.test_a_destination_file_holding_only_comments_is_appended_to`                                                                                                                                                                                        |

## 5. What stays refused

- **Any destination declared inline** (`mod child { … }`): it loads no file.
- **A destination whose `mod` chain is missing or gated**: a `#[cfg(test)]` or
  `#[cfg(feature = …)]` destination for ungated code. In this tree `fault_injection` is refused
  for production code for exactly that reason — its declaration is `#[cfg(test)]`, so M5.3 can
  move only test-gated code there.
- **A `macro_rules` item into a populated destination**, at any position, and after any user in
  its file anywhere.
- **A move-map entry that keeps the item's module**, whatever the kind. A macro call whose key
  tail moved with its neighbours is not a move and is accepted as such.
- **A moved item whose destination key the base tree already holds**, unless the item that holds
  it is moved away or removed by the same change.
- **A name the destination binds to a different target than the source module did**, and a trait
  import the destination has and the source did not, when the moved body could tell.
- **`use super::*;` in a populated destination**, and any glob or `as` rename anywhere in a
  slice. Only a module the slice creates may take `use super::*;`.
- **A resident item edited, widened, narrowed, renamed or renumbered** without the entry that
  records it.
- **An addition that is not a `mod` or a `use`**, and any item the base tree does not have.
- **`impl` splitting**: a block whose method list changes has a new key, which is a `missing
item` plus an `unlisted item`, not a move of that block.
- **A sibling import**: `use super::turn::HolderSlot;` from `identity.rs` is refused by the
  layout import rule (`imports a module or goes through one`), so a moved block that needs a
  sibling's item must take it from the root. Section 8 says what remains unproven there.

## 6. Red first

Every fixture below was run before its rule existed and failed for the reason named. `-I` on
every run, `PYTHONDONTWRITEBYTECODE=1`.

| Fixture                                                                                                                                                                                                                                                                                                                                                                                                                                        | Before the fix                                                                                                                                                  |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `PopulatedTest.test_move_into_a_populated_module_is_conserved`, `test_resident_items_keep_their_keys`                                                                                                                                                                                                                                                                                                                                          | `FAIL: populated module: … which held items in the base tree`                                                                                                   |
| `PopulatedTest.test_renumbered_resident_use_is_refused`                                                                                                                                                                                                                                                                                                                                                                                        | **passed the gate** — not refusing lets a renumbered resident look moved                                                                                        |
| `PopulatedTest.test_moved_item_may_not_take_a_base_key`                                                                                                                                                                                                                                                                                                                                                                                        | no `name collision` line, only `changed item` and `duplicate item`                                                                                              |
| `PopulatedTest.test_macro_rules_into_a_populated_module_fails`                                                                                                                                                                                                                                                                                                                                                                                 | `populated module`, no `macro ordering`                                                                                                                         |
| `PopulatedTest` visibility and import fixtures                                                                                                                                                                                                                                                                                                                                                                                                 | `populated module`                                                                                                                                              |
| `NameTest.test_a_destination_function_of_the_same_name_fails` and the five other binding kinds, `test_a_destination_import_of_the_same_name_fails`, `test_a_name_a_destination_glob_adds_fails`                                                                                                                                                                                                                                                | **passed the gate**: `AssertionError: 0 == 0 : gate passed unexpectedly`                                                                                        |
| `NameTest.test_a_trait_the_destination_imports_and_the_source_did_not_fails`                                                                                                                                                                                                                                                                                                                                                                   | **passed the gate**                                                                                                                                             |
| `CollisionTest.test_an_impl_beside_a_resident_impl_with_an_overlapping_method_fails`                                                                                                                                                                                                                                                                                                                                                           | **passed the gate**: the two keys differ, so conservation saw two `impl` blocks                                                                                 |
| `CollisionTest.test_an_added_import_that_collides_with_a_resident_name_fails`, `test_two_imports_of_one_name_in_one_module_fail`                                                                                                                                                                                                                                                                                                               | **passed the gate**: measured by removing the one call that carries the rule, after which both fixtures exit 0 (`added: use:…import#1`, `added: use:…import#2`) |
| `CollisionTest.test_two_moved_items_of_one_name_in_one_destination_fail`                                                                                                                                                                                                                                                                                                                                                                       | **passed the gate**: `struct Dup` and `type Dup` have different keys                                                                                            |
| `MacroCallTest.test_moving_a_second_call_into_a_module_passes`                                                                                                                                                                                                                                                                                                                                                                                 | `FAIL: missing item: macro_call:store::ladybug::child::m!` plus `addition … has kind 'macro_call'`                                                              |
| `OrderTest.test_a_definition_that_lands_after_its_user_fails`                                                                                                                                                                                                                                                                                                                                                                                  | **passed the gate**: only a populated destination refused a macro                                                                                               |
| `RenameTest.test_an_in_place_rename_of_a_private_item_is_refused`                                                                                                                                                                                                                                                                                                                                                                              | **passed the gate**: the entry read as a move                                                                                                                   |
| `MoveTest.test_a_destination_file_holding_only_comments_is_appended_to`                                                                                                                                                                                                                                                                                                                                                                        | the comment was gone: `AssertionError: 'A destination that holds a note' not found in 'pub(super) fn alpha_two() -> u32 {…'`                                    |
| The green siblings (`test_a_name_the_destination_does_not_bind_passes`, `test_a_name_bound_to_a_moved_sibling_passes`, `test_a_harmless_trait_import_passes`, `test_a_trait_already_in_scope_where_the_block_was_passes`, `CollisionTest.test_an_impl_beside_a_resident_impl_with_other_methods_passes`, `MacroCallTest.test_a_renumbered_call_that_stays_put_is_not_a_move`, `OrderTest.test_a_definition_that_lands_before_its_user_passes`) | passed before and after: they are what the refusals must not swallow                                                                                            |
| The four mover fixtures of the populated move                                                                                                                                                                                                                                                                                                                                                                                                  | `move-store-items: populated target module: store::ladybug::child holds items in the base tree`                                                                 |

Two of the new rules were first written too bluntly, and the retained markers caught it rather
than the fixtures:

- the trait-import rule refused `use super::RowResult;` in `identity.rs` although the root
  _declares_ `RowResult`, so the trait was already in scope where the block was — fixed by
  comparing the import's resolved target with what the source module bound;
- it refused `use super::SEARCH_PAUSE;` although `tokio::task_local!` declares that name, and
  `use super::BRIDGE_ENRICHMENT_TEST_ACTIVE;` although a `#[cfg(test)] std::thread_local!` does —
  fixed by reading the names a macro invocation declares out of its tokens.

### 6.1 The four defects the re-review found

Each was measured the same way, on the gate this change amends:

| Fixture                                                                                 | Before the fix                                                                                                                                                                                                      |
| --------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `QualifiedTest.test_a_read_through_super_that_lands_beside_the_parents_own_name_fails`  | **passed the gate**: `verify-store-move: OK (5 base items conserved, 1 moved, 0 added, 0 changed)`. `super::Top` was read as the bare name `Top`, so the root's own `Top` looked like the same binding              |
| `QualifiedTest.test_a_read_through_two_supers_that_lands_under_another_parent_fails`    | **passed the gate**: `OK (6 base items conserved, …)`; `super::super::Top` resolved in `store`, which the gate never scans, and the empty set read as "unbound"                                                     |
| `QualifiedTest.test_a_moved_import_whose_head_changes_target_fails`                     | **passed the gate**: a moved `use super::super::Top;` lost its head the same way                                                                                                                                    |
| `QualifiedTest.test_a_moved_glob_that_names_another_module_fails`                       | **passed the gate**: `OK (5 base items conserved, 1 moved, …)`; `use super::*;` moved from `store::*` to `store::ladybug::*`                                                                                        |
| `ResidentImportTest.test_a_moved_item_whose_name_a_resident_import_binds_fails`         | **passed the gate**: `OK (6 base items conserved, 1 moved, …)`. The moved item's own name is excluded from the names it reads, so nothing compared it with the resident `use`                                       |
| `ResidentImportTest.test_the_removal_of_the_redundant_import_lets_the_move_through`     | `FAIL: removal …: enclosing module store::ladybug::child is not test-only at base` plus `item is still present at head`, `changed item` for every later `use`, `missing item` for the last ordinal                  |
| the same fixture on the real tree (section 7)                                           | the gate at `HEAD` printed 22 failures over `use:store::ladybug::search::import#14`–`#32` and exited 1; this gate prints `OK (2,458 base items conserved, 1 moved, …)` and exits 0                                  |
| `NameTest.test_a_trait_import_renamed_as_underscore_where_the_source_bound_it_passes`   | `FAIL: trait import: store::ladybug::child imports 'store::ladybug::Counter' as _, which the module the block left did not import …`                                                                                |
| `NameTest.test_a_trait_import_renamed_to_another_name_where_the_source_bound_it_passes` | the same failure, `as Weather`                                                                                                                                                                                      |
| `CollisionTest.test_a_second_trait_impl_of_one_type_in_one_module_fails`                | **passed the gate**: the two keys differ, so the pair read as two conserved `impl` blocks                                                                                                                           |
| `CollisionTest.test_a_moved_item_beside_a_resident_item_of_one_name_fails`              | **passed the gate**: `verify-store-move: OK (4 base items conserved, 1 moved, 0 added, 0 changed)`. A moved `fn limit` beside a resident `const limit` is one name in the value namespace, and nothing compared one |
| `MoveTest.test_a_redundant_import_in_the_destination_is_removed_and_recorded`           | `AssertionError: 'use super::alpha_two;' unexpectedly found in …` — the import stayed, and the tool then refused its own result on the gate                                                                         |

The dropped head and the unrefused resident import are what the re-review found by hand: a move
of `fn reads_parent() { super::Top::n() }` from the root into a child, and a move of
`fn row_flag_true` into `search.rs`, both of which the gate called conserved.

### 6.2 The nine defects the second re-review found

Same method: each fixture was written first, run against the gate this change amends, and the
output recorded. Every one of them printed `OK` (or, where noted, a refusal for the wrong reason)
before the fix.

| Fixture                                                                                   | Before the fix                                                                                                                                                                                                                                         |
| ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `MovedBindingTest.test_a_binding_the_move_brings_in_is_compared`                          | **passed the gate**: `OK (7 base items conserved, 2 moved, 0 added, 0 changed)`. The shadow rule read the destination with the moved items skipped, so a moved `fn limit` bound `limit` invisibly and a moved `fn read` silently rebound its `limit()` |
| `MoveTest` / `RefusalTest` and the reviewer's end-to-end run                              | the same two-item fixture through `move-store-items.py`: `move-store-items: OK (2 moved, 0 added, 0 changed, 0 removed)`, with `read` and `limit` both appended to `child.rs`                                                                          |
| `MovedBindingTest.test_a_moved_braced_import_keeps_its_head`                              | **passed the gate**: `OK (11 base items conserved, 1 moved, 0 added, 1 changed)`. `use super::{helper};` was read as the bare name `helper` in its own module; the unbraced control beside it was already refused                                      |
| `NameTest.test_a_bitwise_or_does_not_hide_a_read`                                         | **passed the gate**: `OK (5 base items conserved, 1 moved, …)`. The closure scan ran from any `\|` to the next, so `(v & 0xFF) \| MASK` hid `MASK` — 67 of the 389 real root items contain a `\|`                                                      |
| `NameTest.test_an_impl_method_does_not_shadow_a_free_read`                                | **passed the gate**: `OK (7 base items conserved, 1 moved, …)`. One declaration set per item, so a method named `limit` hid the free `limit()` its own body calls                                                                                      |
| `ResidentImportTest.test_the_redundant_import_allowance_compares_the_item`                | **passed the gate**: `OK (5 base items conserved, 1 moved, …)`. The allowance matched module and leaf, so `use super::Alpha;` was removed for a moved `fn Alpha` and the type the resident signature reads was gone                                    |
| `ResidentImportTest.test_a_redundant_public_import_is_not_removed`                        | **passed the gate**: `OK (6 base items conserved, 1 moved, …)`; the `pub use` was removed                                                                                                                                                              |
| `NameTest.test_a_destination_glob_the_gate_cannot_read_is_refused`                        | **passed the gate**: `OK (5 base items conserved, 1 moved, …)`. `use proptest::prelude::*;` counted as binding nothing                                                                                                                                 |
| `CollisionTest.test_two_moved_imports_of_one_name_in_one_destination_fail`                | **passed the gate**: `OK (8 base items conserved, 2 moved, …)`; a `use` item claims no name unless the collision rule reads what it binds                                                                                                              |
| `CollisionTest.test_a_moved_import_beside_a_moved_function_of_that_name_fails`            | **passed the gate**: also `OK`, because the resident-name rule skips the moved keys                                                                                                                                                                    |
| `NameTest.test_an_unrelated_item_of_the_imported_name_does_not_hide_a_trait`              | **passed the gate**: `OK (5 base items conserved, 1 moved, …)`. A `fn Write` anywhere in the store switched the trait rule off for `use std::io::Write;`                                                                                               |
| `CollisionTest.test_a_moved_item_beside_a_resident_{unit,tuple}_struct_of_one_name_fails` | **passed the gate**: a `struct` was read as a type alone, so a unit or tuple struct beside a `fn` of its name looked like two namespaces                                                                                                               |
| `CollisionTest.test_a_moved_item_beside_a_resident_braced_struct_passes`                  | passed before and after: it is what the refusal must not swallow                                                                                                                                                                                       |
| `MoveTest.test_a_redundant_import_of_another_item_is_not_removed`                         | the mover took the import of the `struct Alpha` out for a moved `fn Alpha`, then refused its own result on the removal rules — refused, but for a defect the mover had introduced                                                                      |
| `RefusalTest.test_a_public_import_in_the_destination_is_refused`                          | the layout import rule already refused a `pub use` in a destination, so the allowance never saw one: no change, recorded so the gap stays closed                                                                                                       |

The two mover rows are the movers': the gate refuses both fixtures now, and the mover stops
removing an import that does not name the moved item. The gate stood at 2,432 lines before these
rules and at 2,697 after them, which is why the name half is `verify-store-move-names.py` (1,061)
with the gate back at 1,774 in the same change.

### 6.3 The three defects the third re-review found

Same method again: every fixture below was written first, run against the gate this change amends,
and its output recorded.

| Fixture                                                              | Before the fix                                                                                                                                                                                                   |
| -------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------ | ------------------------------------------------------------------------------------------------------------- |
| `VacatedNameTest.test_a_root_reader_of_a_vacated_name_fails`         | **passed the gate**: `OK (5 base items conserved, 1 moved, 0 added, 0 changed)`. `fn helper` moved into `area.rs` while the root's own `caller()` still called it, so the head tree did not compile              |
| `VacatedNameTest.test_a_sibling_import_of_a_vacated_name_fails`      | **passed the gate**: `OK (5 base items conserved, 1 moved, 1 added, 0 changed)`. `area.rs` kept `use super::helper;` after `helper` left the root, and the move added nothing that bound the name again          |
| `VacatedNameTest.test_an_impl_moved_without_its_header_names_fails`  | **passed the gate**: `OK (6 base items conserved, 1 moved, …)`. `impl Marker for Thing` landed in a destination binding neither `Marker` nor `Thing`, and no line of its body names either                       |
| `LocalScopeTest.test_a_closure_parameter_does_not_hide_a_later_read` | **passed the gate**: `OK (6 base items conserved, 1 moved, …)`. `                                                                                                                                                | limit        | `in a closure hid the`limit()`call four lines later, so the call silently rebound to the destination's`limit` |
| `LocalScopeTest.test_a_typed_closure_parameter_binds_only_its_name`  | **passed the gate**: `OK (5 base items conserved, 1 moved, …)`. `                                                                                                                                                | meta: &Value | `made`Value`a local for the whole item, so`Value { … }`rebound to the destination's`Value`                    |
| `LocalScopeTest.test_a_let_path_head_does_not_hide_a_read`           | **passed the gate**: `OK (4 base items conserved, 1 moved, …)`. `let Flag::On = flag` was read as binding `Flag`, so the type the signature names was read nowhere                                               |
| `VisibilityScopeTest.test_a_pub_super_item_moved_into_a_child_fails` | **passed the gate**: `OK (4 base items conserved, 1 moved, …)`. `pub(super) fn helper` moved from the root into `area.rs` with identical tokens: it reached `store` at base and reaches `store::ladybug` at head |

The reviewer measured the first row end to end on the real tree as well, through
`move-store-items.py` and with no hand-written map: moving
`fn:store::ladybug::escape_ladybug_string` into `src/store/ladybug/lexical.rs` printed
`OK (2,458 base items conserved, 1 moved, 0 added, 0 changed)` and exited 0, while the head tree
still had the root calling it at `src/store/ladybug.rs:564`, and `files.rs:5`, `graph_read.rs:3`,
`identity.rs:1`, `intake.rs:1` and `search.rs:3` still said `use super::escape_ladybug_string;`.
The same held for `cypher_float_array` and `parse_metadata_or_warn`.

What each fix reads now:

- **The vacated name.** `_vacated_failures` indexes every reader that stays put by the module its
  path head resolves to, then asks, per moved item, whether the name it took away still resolves to
  the item's new path in that module. A reader that resolved to the item at base and does not at
  head is refused by key, with the path it should have. The same rule catches the sibling import,
  and a root `use` of the moved item — the shape `import: "use"` writes and the delta records —
  passes: `test_a_root_use_of_the_moved_item_passes` and
  `test_a_sibling_import_resolves_through_the_root_use`. Re-pointing a `use` in place is not
  expressible in this gate at all (a `use` item's text is conserved by hash, and a `changes` entry
  covers visibility tokens only), so the re-export is the shape that ships; see section 8.
- **The `impl` header.** `_impl_header_failures` takes the trait and the type `_impl_parts` already
  reads out of the header, and refuses a destination that binds a name the source module bound.
  The fix is the slice's own `file_imports`:
  `VacatedNameTest.test_an_impl_moved_with_its_header_imports_passes` lands the block beside
  `use super::{Marker, Thing};` and prints `OK`, and the mover-side
  `test_an_impl_moved_with_its_file_imports_passes` does the same through the tool.
- **Locals.** `_local_names` returns a region per binding instead of a set of names: a closure
  parameter covers its closure's body, a `let` covers its block from the statement after it, an
  `if let` condition covers the block it guards, a loop binding covers the loop body, and each
  binding covers its own token so the declaration is not read as a use. `_binding_names` reads a
  pattern for the names it introduces — no `::` either side, no `(` or `{` after — which leaves
  `Value` in `Some(Value::Object(obj))` and `Flag` in `Flag::On` reads, and `_before_type` keeps a
  typed closure parameter's `Value` a read. On the real tree this makes 7 root items' hidden reads
  of `Value`, `Connection`, `GraphName`, `MemoryPayload`, `catalog_tables`, `CachedStoreState`,
  `migration`, `ManagedOntologyGraphId`, `limits`, `turn`, `CallerScope`, `SearchPage`,
  `SearchResult`, `SearchVisibility`, `HybridDomainSearchRequest` and `TantivyLexicalRequest`
  visible; three of them read the name at module scope (`plan_hygiene_row` reads `Value` thirteen
  times), and no destination binds one today, so no move changes verdict on them.
- **The visibility scope.** `_resolved_visibility_failures` compares a record the move leaves
  token for token alone by the module it resolves to, and refuses when that module changed. A
  record the slice rewrote is rule 11's, so `pub` → `pub(super)` stays the declared narrowing it
  always was. The root holds 0 `pub(super)` and 0 `pub(in ..)` items today, so nothing live is
  refused.

## 7. Files and acceptance

**Files.** `scripts/verify-store-move.py`, `scripts/verify-store-move-names.py` (new: the name,
shadow, trait-import, glob, name-clash and impl-collision rules, and the `_Scope` they read),
`scripts/move-store-items.py`, `scripts/test_verify_store_move.py` (the populated fixtures moved
out of it), `scripts/test_verify_store_move_populated.py` (new),
`scripts/test_move_store_items.py`, `.github/workflows/ci.yml` (one line, so the new suite runs in
the same step), this document.

The gate loads the new module by path and re-exports every name it defines, because
`move-store-items.py` loads the gate the same way and calls them there; the module supplies the
tokenizer, so both halves read one `Token` class. CI needs no new step: the three suites and the
`ci` gate step all load the gate, which loads the module, so deleting or breaking it fails that
step rather than passing silently. The source-size ratchet measures it like any tracked `.py` and
needs no baseline row while it stays under 3,000.

**Sizes**, physical lines, all under the 3,000-line ceiling and none of them over its
`docs/features-api/source-size-baseline.tsv` row (only `test_verify_store_split.py` has one):
`verify-store-move.py` 1,866; `verify-store-move-names.py` 1,318;
`test_verify_store_move_populated.py` 2,708; `move-store-items.py` 1,531;
`test_move_store_items.py` 1,623; `test_verify_store_move.py` 2,641 — the last was 3,220 in the
change this amends, over the ceiling with no baseline row, and the split is what brings it back
under. The gate was 2,432 before the re-review findings and would have been well over 2,000 after
them, which is why the name rules are a module of their own.

**Acceptance, measured.**

- `python3 -I scripts/test_verify_store_move.py`: 132 tests, OK (the third re-review's fixtures go
  in the populated suite, which is where the name rules' fixtures already live, so this file also
  stays under the ceiling).
- `python3 -I scripts/test_verify_store_move_populated.py`: 87 tests, OK (was 74; the third
  re-review adds `VacatedNameTest`, `LocalScopeTest` and `VisibilityScopeTest`, thirteen tests).
- `python3 -I scripts/test_move_store_items.py`: 72 tests, OK (was 68; `VacatedNameTest` moves a
  reading root item four ways).
- Every other `scripts/test_*.py` suite: all OK.
- `python3 -I scripts/verify-source-size.py --root . --baseline docs/features-api/source-size-baseline.tsv`:
  OK, 380 measured files, 39 baseline rows. The same run in a clean worktree at `HEAD` also says
  380, so the number in the earlier draft of this section was stale, not a file this change adds.
- Every retained move-map marker, on the tree each marker was committed with:
  `verify-store-move.py ci --base-ref HEAD~1` run from the gate at `HEAD` and from the gate in
  this change prints **byte-identical stdout and stderr and returns the same exit code** for all
  eleven (33 files compared: `.out`, `.err`, `.rc` per marker). The six M3/M4 markers print
  `OK (… conserved …)` and exit 0; the five M2 markers have no visibility sibling and fail rule
  11 identically under both versions, which predates this change.
- The same comparison was run with the trait rule widened to every import in the destination
  rather than only those the change adds, to see whether the narrower form was needed for the
  markers. It was not, so the wider form is what ships.
- The same comparison was repeated after the four re-review rules: **all eleven markers print
  byte-identical stdout and stderr and return the same exit code under both versions**, so the
  head resolution, the resident-import refusal, the trait-by-target reading and the trait-impl
  refusal change no retained slice. None of the eleven markers moves a `use` item, so rule 9 and
  the moved-glob rule cannot fire on them.
- The same comparison was repeated after the third re-review's rules, run one marker at a time
  against the pair of trees it was committed between: `git archive` of the marker's introducing
  commit and of its parent, the marker's own map and delta, its visibility file or `{}` where it
  has none, and a second run with a visibility file synthesised from the head tree for the five
  markers that predate rule 11. **All eleven print byte-identical stdout and stderr and return the
  same exit code under both versions** — sixteen runs compared, `.out`, `.err` and `.rc` per run.
  The vacated-name rule changes no retained slice because every one of them re-exports what it
  moves (`use self::turn::{…}`, `pub(crate) use self::identity::{…}`); the scope rule changes none
  because no record moves with its tokens unchanged but its module changed — measured across all
  eleven, 0 resolved-scope changes.

**The M5.3 shape, run on a scratch copy of this tree.** `move-store-items.py` moved
`fn:store::ladybug::row_flag_true` from `src/store/ladybug.rs` into
`src/store/ladybug/search.rs`, twice — plain and with `--rustfmt`:

- `moved: fn:store::ladybug::row_flag_true -> fn:store::ladybug::search::row_flag_true`,
  `removed: use:store::ladybug::search::import#14`, `OK (1 moved, 0 added, 0 changed, 1 removed)`;
- `search.rs` is the only file that differs: the import line is gone from its `use` group and the
  block, doc comment included, is appended after its last item. Every other file of the store is
  byte-identical, so the two `use` groups after `import#14` kept their text;
- the gate accepts the result with `OK (2,458 base items conserved, 1 moved, 0 added, 0 changed)`
  and the gate at `HEAD` refuses it: 22 failures, from `import#14` to the missing `import#32`.
- `lbug` is an external crate, so the moved block needs no new import in `search.rs`; a block that
  did would have the slice append it, as `test_appends_into_an_existing_destination` shows.

**The same shapes on this tree, after the third re-review's rules.** Every run is a scratch copy
of `git archive HEAD src/store/ladybug.rs src/store/ladybug`, moved in place, and then gated
against the untouched extract:

| Slice                                                                                                                                                  | Mover                                         | Gate                                                                                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `escape_ladybug_string` -> `turn.rs`, `"import": "use"`                                                                                                | `OK (1 moved, 1 added, 0 changed, 0 removed)` | `OK (2458 base items conserved, 1 moved, 1 added, 0 changed)`; the root gains `use self::turn::escape_ladybug_string;` and only the root and `turn.rs` differ                             |
| the same slice with `"import": "none"`                                                                                                                 | **refused**: 570 `vacated name` failures      | **refused**, first `fn:store::ladybug::active_generation_of` still reading it in `store::ladybug`; the five `use super::escape_ladybug_string;` imports the reviewer listed are named too |
| `parse_metadata_or_warn` -> `identity.rs`, `"import": "use"`                                                                                           | `OK (1 moved, 1 added, …)`                    | `OK (2458 base items conserved, 1 moved, 1 added, 0 changed)`                                                                                                                             |
| `row_flag_true` -> `identity.rs`, `"import": "use"`                                                                                                    | `OK (1 moved, 1 added, …)`                    | `OK (2458 base items conserved, 1 moved, 1 added, 0 changed)`                                                                                                                             |
| a whole block — `parse_metadata_or_warn`, `extract_row_updated_at_epoch`, `row_flag_true`, `publication_version_of` — into the new file `row_flags.rs` | `OK (4 moved, 5 added, 0 changed, 0 removed)` | `OK (2458 base items conserved, 4 moved, 5 added, 0 changed)`; the root gains `mod row_flags;` and four `use self::row_flags::…` lines, and only the root and `row_flags.rs` differ       |

`cypher_float_array` -> `lexical.rs` is refused, and refused identically by the gate at `HEAD`:
`import cycle between child modules: lexical, search`. `lexical.rs` imports `search`, and the root
re-export gives `search` a log through the root to anything that names the moved item as
`crate::store::ladybug::X`. That is the layer's existing layout rule, not one of these findings;
`turn.rs` and `identity.rs` are the targets that work for these items today.

**Rollback.** Revert this commit; rule 5 reverts to the blanket refusal, the mover to refusing a
populated destination file, and no move is outstanding.

## 8. Where the guarantee is weaker than it reads

- **The name analysis is textual and one-sided.** It refuses a name the destination binds to a
  different target; it accepts one no destination binding names, because a name that stops
  resolving is a compile error rather than a silent change. Two shapes are refused instead: a name
  a move vacates that something left behind still reads, and the trait and type a moved `impl`
  names in its header — a reader that is not the block that moved, or a block whose only mention
  of the name is its header, is a slice the reviewer would have to catch by hand otherwise. That
  reading needs the destination's bindings to be known, and they are not when a glob names a
  module outside the tree: `use proptest::prelude::*;` may supply the name, and then the
  destination does bind it and to something the gate cannot read, so the name is refused instead
  (`_Scope.opaque_globs`). What it still cannot see: what a macro expands to, names a
  `macro_rules!` body introduces, and any type-level question. A local is recognised by `let`,
  `for … in`, a closure's `|…|` and a function parameter list, and each covers only the region it
  is declared in — the block after the `let`, the loop body, the closure body, the function body.
  A `match` binding is not recognised at all, so an arm pattern's name is read as a module-scope
  name: a `match` arm whose pattern name a resident also declares is refused conservatively rather
  than proven, and on this tree 383 items name at least one more binding than they did when locals
  were collected item-wide. The closure reading is textual too: a `|` that opens a parameter list
  is told from a bitwise-or by what stands before it, so a closure written where an operand could
  end is read as an operator and its parameters are refused as reads.
- **A path head is read as a module, not as a scope.** `crate::`, `self::` and a chain of
  `super::` are resolved and compared. `Self::` is **compared as a bare name**: the head is
  dropped and the leaf is read in the item's own module, so `Self::limit` and a module-level
  `limit` are the same read and a `Self::` path that names an associated item of another type is
  refused where nothing changed. A head that names a type (`Alpha::new`) resolves to a module that
  holds nothing, so it is accepted as unbound. A head that is itself a `use` alias of a module is
  not followed. Whether a name exists in the _parent_ of the tree's top — `store::` above
  `store::ladybug` — is unknown, so the two heads that would land there on either side of a move
  are refused rather than compared.
- **The redundant-import allowance is per item and per line.** One moved item, one import of it,
  one production module. The import has to resolve to the moved item and to nothing else: a path
  the base tree declares with two items under one name — a `struct Alpha` and a `fn Alpha` — is
  refused, because removing the import for the function loses the type the module's own signature
  reads. A `pub use` is refused as well, because removing it re-exports less. An import the
  destination holds for a _different_ target is not removed, and then the move is refused as a
  name collision. A moved item beside a resident **braced** `struct` of its own name is not
  refused, because it binds no value; a unit or tuple struct binds one and is refused.
- **The `use` renumbering is paired by text.** Two `use` lines of identical text in one module are
  interchangeable, so which ordinal each ends with is not proof of anything — the text is the
  same either way. A removal that shifts ordinals in a module where something else also inserted
  a `use` is not paired at all, and reads as `changed item` plus `unlisted item`.
- **A vacated name is followed through the module it was read in, and no further.** The rule
  resolves a reader's path head with `_resolved_module` and then asks `_Scope` what the name means
  there, so a bare read in the module the item left, a `use super::name` one level down, a
  `crate::store::ladybug::name` anywhere, and a name a sibling gets through `use super::*;` are all
  covered. What it does not cover: a head that is itself an alias of a module (`use super::area as
a; a::helper` — the same alias limit the path-head bullet below records), a reader outside
  `src/store/ladybug*`, which the gate never scans, and a re-pointed import. A `use` item's text is
  conserved by hash and a `changes` entry covers visibility tokens only, so a slice cannot rewrite
  `use super::helper;` into `use super::lexical::helper;` in place; the re-export the `use` import
  form writes — `use self::lexical::helper;` in the root — is what keeps an import beside the
  vacated name resolving, and the marker set shows that is the shape the M2/M3 slices already used.
  A reader the rule cannot resolve is not refused, and a move that leaves one is still the one
  shape where a green run does not prove the tree compiles.
- **A moved `impl` needs its header in scope, and its header only.** `_impl_header_failures` reads
  the trait and type leaves `_impl_parts` already extracts, so `impl<T> Marker for T where ..`
  checks `Marker` and `T`, and a path-written header (`impl crate::x::Marker for Thing`) checks the
  leaves of both. A name that itself lives outside the store — `impl std::fmt::Debug for Thing` —
  is left to the compiler, because the source module did not bind it in this tree either.
- **A scope-relative visibility is compared only when the slice left its tokens alone.** Rule 11
  states the tokens, so a slice that rewrites `pub(super)` to `pub(crate)` is already recorded and
  `_resolved_visibility_failures` steps aside: the file says what the slice decided. The tokens
  that move unchanged are refused when they mean another module. Consequence: a deliberate
  narrowing of a `pub(super)` item into a child cannot be written as `pub(super)` at all — the
  slice has to write the absolute `pub(in crate::…)` that keeps the scope it had and let rule 11
  record the rewrite, because nothing else in the file format can say "narrow on purpose". The
  store root holds no `pub(super)` or `pub(in ..)` item today, so no move hits this.
- **A trait import is judged by the syntax that a trait can change.** Method calls and `?` are
  covered; a `for` loop, `.await` and operator traits resolve through impls that are global, not
  through scope. If that reading is wrong, the gate is too permissive for exactly those shapes.
- **`impl` identity is a name, not a type.** Two blocks are treated as one type when the
  identifier after `impl` (or after its `for`) matches, so `impl<T> Foo<T>` and `impl Foo<u32>`
  collide and `impl<T> Default for T` matches nothing useful.
- **Two identical macro calls in one module are indistinguishable.** They share a path and a
  hash, so a move that swaps one for the other passes; the text is the same either way.
- **The mover cannot move a `macro_call`.** `MOVABLE_KINDS` has no such kind, so the renumbering
  case is reachable only through a hand-written plan — which is exactly what section 3.7 exists
  for.
- **A private `use` in the root is not reachable from a child.** The name rule now says so
  precisely: a moved block whose free name the root imports privately has no binding at the
  destination, so the move is accepted and the compiler refuses it. M5.3 will need the root's
  `use` lines widened to `pub(super)` — a listed visibility change on a `use` item, which rule 11
  records but does not prove is enough.
- **Order is only refused for `macro_rules`.** A `const` or a `static` a moved block reads is
  order-insensitive at item scope; a value-level dependency on file order is not something the
  gate can see.
- **Ordinals are per module and per kind.** An appended `use` group keeps resident ordinals only
  while rustfmt leaves it in its own group. `--rustfmt` in the mover, and the formatter check in
  CI, are what keep that true; a slice that inserts a `use` into an existing group is refused
  rather than renumbered.
- **`#[cfg(test)]` is read per module, not per item.** A destination whose _items_ are test-only
  is fine for production code; the gate checks the module's gate, not what its residents compile
  into.
- **The mover appends.** A slice that wants a block in the middle of an existing area file is
  refused, not placed. With the comment-only fix it appends to _every_ declared destination file,
  which also means the mover will not tidy a file it lands in.
- **Defect 5 is open.** The mover cannot target `src/store/ladybug.rs`; see section 2.
