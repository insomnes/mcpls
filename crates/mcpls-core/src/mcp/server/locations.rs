//! URI formatting for completed navigation results.

use std::path::Path;

use url::Url;

use super::McplsServer;
use crate::bridge::{Location, NavigationResult, WorkspaceRoots, uri_to_path};
use crate::config::LocationFormat;

impl McplsServer {
    pub(super) fn format_navigation_locations(
        &self,
        mut result: NavigationResult,
    ) -> NavigationResult {
        result.workspace_root =
            self.relativize_locations(&mut result.locations, |entry| &mut entry.location.inner);
        result
    }

    /// Selects the first configured root that can shorten a location. This
    /// runs after target generation and source enrichment, which use absolute URIs.
    pub(super) fn relativize_locations<T>(
        &self,
        entries: &mut [T],
        location: impl Fn(&mut T) -> &mut Location,
    ) -> Option<String> {
        if self.context.mcp.location_format != LocationFormat::Relative {
            return None;
        }
        let roots = &self.context.workspace_roots;
        for root in roots.canonical() {
            let Ok(base) = Url::from_directory_path(root) else {
                continue;
            };
            let mut shortened = false;
            for entry in &mut *entries {
                let item = location(entry);
                if let Some(relative) = relative_uri(item, roots, root, &base) {
                    item.uri = relative.into();
                    shortened = true;
                }
            }
            if shortened {
                return Some(base.into());
            }
        }
        None
    }
}

fn relative_uri<'a>(
    location: &'a Location,
    roots: &WorkspaceRoots,
    root: &Path,
    base: &Url,
) -> Option<&'a str> {
    let uri = location.uri.as_ref();
    let rest = uri.strip_prefix(base.as_str())?;
    if location.out_of_workspace
        || rest.is_empty()
        || rest.starts_with('/')
        || rest
            .split('/')
            .next()
            .is_some_and(|first| first.contains(':'))
        || rest.contains(['?', '#', '\\'])
    {
        return None;
    }
    let path = uri_to_path(&location.uri)?;
    if roots.canonical_root_of(&path) != Some(root) {
        return None;
    }
    (base.join(rest).ok()?.as_str() == uri).then_some(rest)
}
