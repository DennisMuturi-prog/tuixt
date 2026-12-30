use std::path::Path;

use gen_lsp_types::Uri;

use crate::lsp::path_to_uri;

pub(in crate::app) fn file_path_to_uri(file_path: &str) -> Option<Uri> {
    if file_path.is_empty() {
        return None;
    }
    path_to_uri(Path::new(file_path))
}

#[derive(Debug)]
pub(in crate::app) struct OpenLspDocument {
    uri: Uri,
    version: i32,
    formatting_pending_version: Option<i32>,
}

impl OpenLspDocument {
    #[must_use]
    pub(in crate::app) fn uri(&self) -> &Uri {
        &self.uri
    }

    #[must_use]
    pub(in crate::app) fn version(&self) -> i32 {
        self.version
    }

    #[must_use]
    pub(in crate::app) fn next_version(&self) -> i32 {
        self.version.saturating_add(1)
    }

    pub(in crate::app) fn set_version(&mut self, version: i32) {
        self.version = version;
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::app) fn formatting_pending_version(&self) -> Option<i32> {
        self.formatting_pending_version
    }

    pub(in crate::app) fn set_formatting_pending(&mut self, version: i32) {
        self.formatting_pending_version = Some(version);
    }

    pub(in crate::app) fn take_formatting_pending(&mut self) -> Option<i32> {
        self.formatting_pending_version.take()
    }

    pub(in crate::app) fn clear_formatting_pending(&mut self) {
        self.formatting_pending_version = None;
    }
}

#[derive(Debug)]
pub(in crate::app) enum DocumentLspState {
    NoUri,
    Closed { uri: Uri, version: i32 },
    Open(OpenLspDocument),
}

impl DocumentLspState {
    #[must_use]
    pub(in crate::app) fn from_file_path(file_path: &str) -> Self {
        match file_path_to_uri(file_path) {
            Some(uri) => Self::Closed { uri, version: 0 },
            None => Self::NoUri,
        }
    }

    #[must_use]
    pub(in crate::app) fn uri(&self) -> Option<&Uri> {
        match self {
            Self::NoUri => None,
            Self::Closed { uri, .. } => Some(uri),
            Self::Open(open) => Some(&open.uri),
        }
    }

    #[must_use]
    pub(in crate::app) fn version(&self) -> i32 {
        match self {
            Self::NoUri => 0,
            Self::Closed { version, .. } => *version,
            Self::Open(open) => open.version,
        }
    }

    #[must_use]
    pub(in crate::app) fn is_open(&self) -> bool {
        matches!(self, Self::Open(_))
    }

    #[must_use]
    pub(in crate::app) fn as_open(&self) -> Option<&OpenLspDocument> {
        match self {
            Self::Open(open) => Some(open),
            Self::NoUri | Self::Closed { .. } => None,
        }
    }

    pub(in crate::app) fn as_open_mut(&mut self) -> Option<&mut OpenLspDocument> {
        match self {
            Self::Open(open) => Some(open),
            Self::NoUri | Self::Closed { .. } => None,
        }
    }

    #[must_use]
    pub(in crate::app) fn open_params(&self) -> Option<(&Uri, i32)> {
        match self {
            Self::Closed { uri, version } => Some((uri, *version)),
            Self::NoUri | Self::Open(_) => None,
        }
    }

    pub(in crate::app) fn mark_opened(&mut self) {
        match std::mem::replace(self, Self::NoUri) {
            Self::Closed { uri, version } => {
                *self = Self::Open(OpenLspDocument {
                    uri,
                    version,
                    formatting_pending_version: None,
                });
            }
            other => *self = other,
        }
    }

    pub(in crate::app) fn mark_closed(&mut self) -> Option<Uri> {
        match std::mem::replace(self, Self::NoUri) {
            Self::Open(open) => {
                let closed_uri = open.uri.clone();
                *self = Self::Closed {
                    uri: open.uri,
                    version: open.version,
                };
                Some(closed_uri)
            }
            other => {
                *self = other;
                None
            }
        }
    }

    pub(in crate::app) fn clear_formatting_pending(&mut self) {
        if let Some(open) = self.as_open_mut() {
            open.clear_formatting_pending();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::app) fn formatting_pending_version(&self) -> Option<i32> {
        self.as_open()
            .and_then(OpenLspDocument::formatting_pending_version)
    }

    #[cfg(test)]
    pub(in crate::app) fn set_open_for_test(&mut self, uri: Uri, version: i32) {
        *self = Self::Open(OpenLspDocument {
            uri,
            version,
            formatting_pending_version: None,
        });
    }

    #[cfg(test)]
    pub(in crate::app) fn set_closed_for_test(&mut self, uri: Uri, version: i32) {
        *self = Self::Closed { uri, version };
    }

    #[cfg(test)]
    pub(in crate::app) fn set_version_for_test(&mut self, version: i32) {
        match self {
            Self::Closed { version: v, .. } => *v = version,
            Self::Open(open) => open.version = version,
            Self::NoUri => panic!("cannot set version on NoUri document"),
        }
    }
}
