mod commands;
mod r_select;
mod resolution;
mod sync;
pub mod utils;

pub use crate::{Context, RCommandLookup, ResolveMode};
#[cfg(feature = "self-update")]
pub use commands::update_rv;
pub use commands::{
    SCRIPT_CONFIG_RE, export_renv, extract_script_config, find_r_repositories, init,
    init_structure, migrate_renv, tree,
};
pub use r_select::{RSelectError, resolve_r_lookup};
pub use resolution::resolve_dependencies;
pub use sync::SyncHelper;
pub use utils::OutputFormat;
