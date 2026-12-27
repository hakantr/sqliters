//! Static, memory-safe Rust extension registry (`K10-1`).
//!
//! Replaces dynamic C `.so`/`.dll` `dlopen` loading with an explicit, capability-gated,
//! `#![forbid(unsafe_code)]` registry of pure-Rust SQLite extensions (scalar/aggregate/window
//! functions, collations, virtual table modules, and VFS hooks).
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use sqliters_types::{ErrorCode, Result, SqliteError};

use crate::Connection;

/// Capability/permission bitmask declared by a static extension and checked against caller
/// policy when registering extensions onto a [`Connection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExtensionCapabilities(u32);

impl ExtensionCapabilities {
    /// No capabilities granted.
    pub const NONE: Self = Self(0);
    /// May register scalar SQL functions.
    pub const SCALAR_FUNCTIONS: Self = Self(1 << 0);
    /// May register aggregate SQL functions.
    pub const AGGREGATE_FUNCTIONS: Self = Self(1 << 1);
    /// May register window SQL functions.
    pub const WINDOW_FUNCTIONS: Self = Self(1 << 2);
    /// May register custom collation sequences.
    pub const COLLATIONS: Self = Self(1 << 3);
    /// May register virtual table modules.
    pub const VIRTUAL_TABLES: Self = Self(1 << 4);
    /// May interact with or register a custom VFS.
    pub const VFS: Self = Self(1 << 5);
    /// All standard capabilities.
    pub const ALL: Self = Self(
        Self::SCALAR_FUNCTIONS.0
            | Self::AGGREGATE_FUNCTIONS.0
            | Self::WINDOW_FUNCTIONS.0
            | Self::COLLATIONS.0
            | Self::VIRTUAL_TABLES.0
            | Self::VFS.0,
    );

    /// Returns the raw bit representation.
    #[inline]
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Constructs capabilities from raw bits, ignoring unknown bits.
    #[inline]
    #[must_use]
    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & Self::ALL.0)
    }

    /// Returns `true` if no capability bits are set.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if every capability bit in `other` is present in `self`.
    #[inline]
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Combines two capability sets.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the intersection of two capability sets.
    #[inline]
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl std::ops::BitOr for ExtensionCapabilities {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl std::ops::BitAnd for ExtensionCapabilities {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        self.intersection(rhs)
    }
}

/// Static metadata describing a registered pure-Rust extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionDescriptor {
    pub name: String,
    pub version: String,
    pub capabilities: ExtensionCapabilities,
    pub description: String,
}

impl ExtensionDescriptor {
    /// Creates a new descriptor with the given name, version, and required capabilities.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        capabilities: ExtensionCapabilities,
    ) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            capabilities,
            description: String::new(),
        }
    }

    /// Attaches a human-readable description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

type ExtensionHook = Arc<dyn Fn(&Connection) -> Result<()> + Send + Sync>;

struct RegisteredExtension {
    descriptor: ExtensionDescriptor,
    hook: ExtensionHook,
}

/// Thread-safe, pure-Rust static extension registry (`K10-1`).
///
/// Extensions are registered once with their [`ExtensionDescriptor`] (including declared
/// [`ExtensionCapabilities`]) and an installation closure `Fn(&Connection) -> Result<()>`,
/// then installed onto connections explicitly by name or filtered by an allowed capability
/// policy via [`ExtensionRegistry::register_allowed`].
#[derive(Default, Clone)]
pub struct ExtensionRegistry {
    entries: Arc<RwLock<BTreeMap<String, RegisteredExtension>>>,
}

impl std::fmt::Debug for ExtensionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names = self.list();
        f.debug_struct("ExtensionRegistry")
            .field("count", &names.len())
            .field("extensions", &names)
            .finish()
    }
}

impl ExtensionRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers (or replaces by case-insensitive name) a static extension and its connection
    /// installation hook.
    pub fn register<F>(&self, descriptor: ExtensionDescriptor, init: F) -> Result<()>
    where
        F: Fn(&Connection) -> Result<()> + Send + Sync + 'static,
    {
        if descriptor.name.trim().is_empty() {
            return Err(SqliteError::new(
                ErrorCode::Misuse,
                "extension name must not be empty",
            ));
        }
        let key = descriptor.name.to_ascii_lowercase();
        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(
            key,
            RegisteredExtension {
                descriptor,
                hook: Arc::new(init),
            },
        );
        Ok(())
    }

    /// Removes an extension by name, returning its descriptor if it was registered.
    pub fn unregister(&self, name: &str) -> Option<ExtensionDescriptor> {
        let key = name.to_ascii_lowercase();
        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&key).map(|entry| entry.descriptor)
    }

    /// Looks up an extension descriptor by name (case-insensitive).
    #[must_use]
    pub fn get(&self, name: &str) -> Option<ExtensionDescriptor> {
        let key = name.to_ascii_lowercase();
        let guard = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(&key).map(|entry| entry.descriptor.clone())
    }

    /// Lists all registered extension descriptors in deterministic name order.
    #[must_use]
    pub fn list(&self) -> Vec<ExtensionDescriptor> {
        let guard = self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .map(|entry| entry.descriptor.clone())
            .collect()
    }

    /// Returns the number of registered extensions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Returns `true` if no extensions are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Loads a named extension into `conn` if its declared capabilities are permitted by
    /// `allowed_caps`. Returns `SQLITE_NOTFOUND` if unknown or `SQLITE_AUTH` if disallowed.
    pub fn load_with_caps(
        &self,
        conn: &Connection,
        name: &str,
        allowed_caps: ExtensionCapabilities,
    ) -> Result<()> {
        let key = name.to_ascii_lowercase();
        let (desc, hook) = {
            let guard = self
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get(&key) else {
                return Err(SqliteError::new(
                    ErrorCode::NotFound,
                    format!("extension not registered: {name}"),
                ));
            };
            (entry.descriptor.clone(), Arc::clone(&entry.hook))
        };
        if !allowed_caps.contains(desc.capabilities) {
            return Err(SqliteError::new(
                ErrorCode::Auth,
                format!(
                    "extension \"{}\" requires capabilities (0x{:x}) outside allowed mask (0x{:x})",
                    desc.name,
                    desc.capabilities.bits(),
                    allowed_caps.bits()
                ),
            ));
        }
        hook(conn)
    }

    /// Loads a named extension into `conn` with [`ExtensionCapabilities::ALL`].
    pub fn load(&self, conn: &Connection, name: &str) -> Result<()> {
        self.load_with_caps(conn, name, ExtensionCapabilities::ALL)
    }

    /// Installs every registered extension whose required capabilities are a subset of
    /// `allowed_caps` onto `conn`, returning the names of the installed extensions in order.
    pub fn register_allowed(
        &self,
        conn: &Connection,
        allowed_caps: ExtensionCapabilities,
    ) -> Result<Vec<String>> {
        let candidates: Vec<(String, ExtensionHook)> = {
            let guard = self
                .entries
                .read()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|entry| allowed_caps.contains(entry.descriptor.capabilities))
                .map(|entry| (entry.descriptor.name.clone(), Arc::clone(&entry.hook)))
                .collect()
        };
        let mut installed = Vec::with_capacity(candidates.len());
        for (name, hook) in candidates {
            hook(conn)?;
            installed.push(name);
        }
        Ok(installed)
    }
}
