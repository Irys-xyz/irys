//! Boundary guard: the pure VDF check functions live in `irys_vdf::verify`, not
//! redefined inside the actor validation modules. Reintroducing a local copy
//! would re-split the consensus-critical VDF check surface across crates.

#[test]
fn vdf_check_functions_are_centralised_in_irys_vdf() {
    const BLOCK_VALIDATION: &str = include_str!("../../src/block_validation.rs");
    const VALIDATION_SERVICE: &str = include_str!("../../src/validation_service.rs");
    const BLOCK_VALIDATION_TASK: &str =
        include_str!("../../src/validation_service/block_validation_task.rs");

    // Neither check may be re-defined in the actor validation modules.
    for (name, src) in [
        ("block_validation.rs", BLOCK_VALIDATION),
        ("validation_service.rs", VALIDATION_SERVICE),
        ("block_validation_task.rs", BLOCK_VALIDATION_TASK),
    ] {
        assert!(
            !src.contains("fn is_seed_data_valid"),
            "{name} must not define is_seed_data_valid; it now lives in irys_vdf::verify"
        );
        assert!(
            !src.contains("fn prev_output_is_valid"),
            "{name} must not define prev_output_is_valid; it now lives in irys_vdf::verify"
        );
    }

    // Each consumer must reach the checks through the irys_vdf::verify facade.
    // Match the actual CALL shape — a direct `irys_vdf::verify::<symbol>(` call, or
    // a facade import plus a bare `<symbol>(` call — so a grouped import
    // (`use irys_vdf::verify::{is_seed_data_valid, prev_output_is_valid};`) still
    // passes while a stray mention in a comment can no longer mask a deleted call.
    let reaches_via_facade = |src: &str, symbol: &str| {
        let direct_call = format!("irys_vdf::verify::{symbol}(");
        let single_import = format!("use irys_vdf::verify::{symbol}");
        let grouped_import = "use irys_vdf::verify::{";
        let call = format!("{symbol}(");

        src.contains(&direct_call)
            || ((src.contains(&single_import)
                || (src.contains(grouped_import) && src.contains(symbol)))
                && src.contains(&call))
    };
    assert!(
        reaches_via_facade(BLOCK_VALIDATION, "is_seed_data_valid"),
        "block_validation.rs must reach is_seed_data_valid via the irys_vdf::verify facade"
    );
    assert!(
        reaches_via_facade(BLOCK_VALIDATION, "prev_output_is_valid"),
        "block_validation.rs must reach prev_output_is_valid via the irys_vdf::verify facade"
    );
    assert!(
        reaches_via_facade(VALIDATION_SERVICE, "is_seed_data_valid"),
        "validation_service.rs must reach is_seed_data_valid via the irys_vdf::verify facade"
    );
    assert!(
        reaches_via_facade(BLOCK_VALIDATION_TASK, "is_seed_data_valid"),
        "block_validation_task.rs must reach is_seed_data_valid via the irys_vdf::verify facade"
    );
}

/// The step-count guard is the sole gate between network data and
/// `first_step_number()`'s saturated nonsense value for malformed counts (and,
/// historically, an abort-class underflow). Every other caller runs after
/// prevalidation or on trusted ancestors, so if a refactor drops this call
/// from `prevalidate_block`, a crafted step count flows into continuity and
/// seed maths unchecked — pin the call here.
#[test]
fn prevalidate_block_calls_vdf_step_count_is_consistent() {
    const BLOCK_VALIDATION: &str = include_str!("../../src/block_validation.rs");
    let start = BLOCK_VALIDATION
        .find("pub async fn prevalidate_block")
        .expect("prevalidate_block must exist in block_validation.rs");
    let rest = &BLOCK_VALIDATION[start + "pub async fn prevalidate_block".len()..];
    let end = rest.find("\npub ").unwrap_or(rest.len());
    // Match the CALL shape (name + opening paren): comments in the body
    // mention the guard by name, so a bare-substring check could pass with
    // the call deleted.
    assert!(
        rest[..end].contains("vdf_step_count_is_consistent("),
        "prevalidate_block must call vdf_step_count_is_consistent: it is the only \
         guard between gossip data and first_step_number's saturated value for \
         malformed step counts."
    );
}

/// Tier 1b guard: `validation_service.rs` deleted the buffer-based previous-step
/// continuity check (`ensure!(stored_previous_step == vdf_info.prev_output)`),
/// relying instead on the block-rooted `prev_output_is_valid` running inside the
/// mandatory `prevalidate_block` pass. If a refactor moves or removes that call,
/// the deletion would silently drop VDF lineage continuity — so pin it here.
#[test]
fn prevalidate_block_calls_prev_output_is_valid() {
    const BLOCK_VALIDATION: &str = include_str!("../../src/block_validation.rs");
    let start = BLOCK_VALIDATION
        .find("pub async fn prevalidate_block")
        .expect("prevalidate_block must exist in block_validation.rs");
    // Scope to the fn body: from just past its name to the next top-level `pub` item.
    let rest = &BLOCK_VALIDATION[start + "pub async fn prevalidate_block".len()..];
    let end = rest.find("\npub ").unwrap_or(rest.len());
    // Match the CALL shape (facade path + opening paren), not the bare symbol:
    // comments inside prevalidate_block mention `prev_output_is_valid` by name,
    // so a bare-substring guard would still pass after the call was deleted.
    assert!(
        rest[..end].contains("verify::prev_output_is_valid("),
        "prevalidate_block must call verify::prev_output_is_valid: Tier 1b removed the \
         buffer-based previous-step continuity check in validation_service.rs and depends on \
         this block-rooted check running in mandatory prevalidation."
    );
}
