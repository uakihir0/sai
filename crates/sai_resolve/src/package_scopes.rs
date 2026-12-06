//! Phase 1 declaration collection and local module import resolution.
//!
//! Callers provide item trees that have already passed `@target` filtering.
//! [`collect_phase1`] builds direct declaration scopes. The
//! [`collect_local_module_alias_bindings`] pass then inserts local module
//! aliases, resolves item imports from local modules and interfaces, and
//! computes local `pub use` members. The foreign-scope entry point also
//! resolves selected active source dependency modules and their finalized
//! member namespaces. Test-only imports without test analysis and the
//! canonical prelude table remain deferred.
//! Extern-function children are checked against their validated target
//! attributes here because they are represented as children of an extern block
//! in the item tree.

use super::{ChildEntry, ModuleData, ModuleId, ModuleTree};
use crate::module_member_lookup::{ModuleMemberIndex, ModuleMemberLookup, ModuleTarget};
use crate::module_target::{ModuleTargetError, resolve_foreign_module_target};
use crate::prelude::PrimTy;
use crate::use_binding::{UseBindingNameError, derive_use_binding_name};
use crate::use_item_binding::{UseItemBindingError, derive_use_item_binding};
use crate::use_path::{ParsedUsePath, UsePathError, parse_use_path};
use crate::use_target::{UseTarget, UseTargetError, resolve_parsed_use_target};
use sai_diagnostics::{
    Child, ChildKind, Code, Diagnostic, Location, Related, Severity, SourceRef, Value,
};
use sai_hir::attrs::{
    AttributeTarget, TargetCfg, TargetKind, ValidatedExportName, validate_export_name,
};
use sai_hir::item_tree::{
    AttrName, ErasedAstId, ItemTreeKind, TargetFilterResult, UseEntry,
    interface_member_path_component, interface_member_path_disambiguator,
};
use sai_hir::{
    BindingId, DefId, DefPath, DefPathData, DefPathError, DefPathHash, DefPathInterner,
    DefPathInternerError, DisambiguatedDefPathData, LocalDefId, OwnerId, PackageId, Symbol,
    Visibility,
};
use sai_intern::{InternError, Interner, LookupError, PackageIdError, PackageInterner};
use sai_syntax::{
    GreenElement, GreenNode, SyntaxNode,
    ast::{self, AstNode, AstToken},
};
use sai_vfs::{FileId, PackageKey, SourceFile, Span, TextRange, TextSize};
use sai_wit::{ViewInterface, WitUnitKind, WitView, WitViewOriginIdentity};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// The entity kind stored by a declaration binding.
///
/// The variants match the name-resolution model in impl/03 §3.4. The current
/// collectors construct module-level items and local modules.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DefKind {
    Fn,
    AssocFn,
    Struct,
    Enum,
    Variant,
    Distinct,
    Refined,
    Alias,
    Resource,
    Trait,
    TyParam,
    ConstParam,
    Const,
    Effect,
    Interface,
    World,
    WorldFn,
    ExternFn,
    Closure,
    AsyncBlock,
    AssocTy,
    Module,
}

/// A resolved entity used in module namespace bindings.
///
/// Later resolver phases extend this with interfaces, imported items, and
/// locals. Primitive type resolutions are represented here but are not yet
/// inserted into owner or package scopes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Res {
    Def(DefKind, DefId),
    PrimTy(PrimTy),
    Local(BindingId),
    Err,
    /// A binding from a `requires test` dependency whose target has not been
    /// resolved in this build.
    TestOnly(ImportIndex),
}

/// The resolution attached to one path node.
///
/// `resolved_segments` is the number of path segments covered by `base`;
/// `segment_count` is the path's segment count. For a local receiver such as
/// `x.a.b`, local resolution records `x`'s `Path` node and its one segment;
/// the trailing field accesses remain for later member and type resolution.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PathRes {
    pub base: Res,
    pub resolved_segments: u32,
    pub segment_count: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingOrigin {
    Decl,
    Use { import: ImportIndex },
    PubUse { import: ImportIndex },
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ImportIndex(pub u32);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportBinding {
    pub use_ast_id: ErasedAstId,
    pub item_index: Option<u32>,
    pub name: Symbol,
    pub name_span: Span,
    pub res: Res,
    pub is_pub: bool,
    pub test_only: bool,
    /// Retained so inactive uses still participate in module-scope conflicts.
    pub inactive: bool,
    /// Retained so package-classification failures still participate in
    /// module-scope conflicts without entering member lookup.
    pub retain_for_conflicts: bool,
}

#[derive(Clone, Debug)]
struct PendingLocalUseItem {
    module: ModuleId,
    target: PendingItemTarget,
    item_index: u32,
    import: ImportIndex,
    source_name: Symbol,
    binding_name: Symbol,
    source_span: Span,
    binding_span: Span,
    alias_case_mismatch: bool,
    is_pub: bool,
    test_only: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingItemTarget {
    LocalModule(ModuleId),
    ForeignModule {
        package_scope_index: usize,
        module: ModuleId,
    },
    WitInterface {
        view_index: usize,
        interface: DefId,
        /// Present when a source interface was replaced by this generated
        /// view using its canonical origin identity.
        source_interface: Option<DefId>,
    },
    LocalInterface(DefId),
    /// A module of an implicit toolchain package (`sai:core`) that has
    /// no source tree. Member lookup resolves against the synthesized
    /// item tables instead of package scopes.
    ImplicitCoreModule {
        /// The synthesized module name, such as `num`.
        module_name: Symbol,
    },
    Deferred,
    Inactive,
    Unavailable,
    UnknownPackage,
    StageGated,
    TestOnly,
}

/// The resolver-facing subset of a package requirement.
///
/// Package resolution owns the full contract. Name resolution needs only the
/// versionless identity, target restriction, and test-edge classification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackageUseRequirement {
    pub identity: String,
    pub declaration_order: u32,
    pub only: Option<Arc<[String]>>,
    pub test: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub res: Res,
    /// Decoded-source range of the declared name.
    pub name_span: Span,
    pub origin: BindingOrigin,
    /// Effective visibility after declaration-specific rules.
    pub visibility: Visibility,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Phase1ModuleScopes {
    /// Canonical local definition path for this module; the package root has
    /// an empty path.
    pub module_def_id: LocalDefId,
    /// Direct lookup by session-local symbol. This map is not traversed to
    /// generate output; all diagnostic ordering comes from the source walk.
    pub declared: HashMap<Symbol, Binding>,
    /// Module member namespace, including declarations and local `pub use`s.
    pub members: HashMap<Symbol, Binding>,
    /// Source-only re-exports retained when a dependent-facing generated WIT
    /// view is unavailable. These bindings support analysis inside the
    /// validated active source closure without entering ordinary module scope.
    pub(crate) deferred_source_members: HashMap<Symbol, Binding>,
    /// Public imports withheld from ordinary member lookup. They still
    /// participate in source-order conflict diagnostics.
    pub(crate) withheld_public_imports: HashSet<ImportIndex>,
    /// Module-level scope after local aliases and resolved item imports.
    pub scope: HashMap<Symbol, Binding>,
    /// Use bindings retained in source order for later resolution stages.
    pub imports: Vec<ImportBinding>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceScope {
    /// Direct interface members keyed by their source spelling.
    pub members: HashMap<Symbol, Binding>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Phase1PackageScopes {
    /// Module index is the corresponding `ModuleId::raw()` value.
    pub modules: Vec<Phase1ModuleScopes>,
    /// Direct members of local interfaces, keyed by canonical interface ID.
    pub interfaces: HashMap<DefId, InterfaceScope>,
    /// First definition for each export name in a root core-module build.
    pub exports: BTreeMap<String, LocalDefId>,
    /// Direct top-level HIR owners in module and source order. This owner
    /// index includes declarations with duplicate or recovery names when
    /// Phase 1 assigned them a canonical path. Nested members and synthetic
    /// owners remain in their dedicated descriptor tables.
    pub top_level_owners: Vec<TopLevelOwnerDescriptor>,
    /// Top-level function owners in module and source order. These IDs are
    /// retained at the point Phase 1 interns them, so duplicate declarations
    /// and declarations with recovery names remain addressable by HIR
    /// lowering.
    pub function_owners: Vec<FunctionOwnerDescriptor>,
    /// Top-level invariant owners in module and source order. IDs are
    /// retained at the point Phase 1 interns them, including invariants whose
    /// item-tree name is the recovery symbol.
    pub invariant_owners: Vec<InvariantOwnerDescriptor>,
    /// Top-level refined and distinct owners with refinement predicates, in
    /// module and source order. Distinct declarations without a refinement
    /// clause are not included.
    pub refinement_predicate_owners: Vec<RefinementPredicateOwnerDescriptor>,
    /// Extern function owners in module, block, and source order. Each
    /// descriptor retains both the function and its enclosing block identity.
    pub extern_function_owners: Vec<ExternFunctionOwnerDescriptor>,
    /// Target-attribute and Phase-1 declaration diagnostics, sorted by
    /// source-relative file path and byte offset. Module-tree diagnostics
    /// remain owned by `module_tree`.
    pub diagnostics: Vec<Diagnostic>,
}

/// Source descriptor for one top-level function HIR owner.
///
/// `item_id` is meaningful only with `file`; callers must resolve it through
/// the current snapshot's `AstIdMap` before lowering. The canonical owner ID
/// was generated by the same Phase 1 traversal that assigns declaration
/// disambiguators.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FunctionOwnerDescriptor {
    pub owner: OwnerId,
    pub file: FileId,
    pub item_id: ErasedAstId,
}

/// Source descriptor for one top-level invariant HIR owner.
///
/// `item_id` is meaningful only with `file`; callers must resolve it through
/// the current snapshot's `AstIdMap` before lowering. The canonical owner ID
/// was generated by the same Phase 1 traversal that assigns declaration
/// disambiguators.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct InvariantOwnerDescriptor {
    pub owner: OwnerId,
    pub file: FileId,
    pub item_id: ErasedAstId,
}

/// Kind of top-level owner that contributes a refinement predicate.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RefinementPredicateOwnerKind {
    Refined,
    Distinct,
}

/// Source descriptor for a top-level refined or refinement-bearing distinct
/// HIR owner.
///
/// `item_id` is meaningful only with `file`; callers must resolve it through
/// the current snapshot's `AstIdMap` before lowering. The canonical owner ID
/// was generated by the same Phase 1 traversal that assigns declaration
/// disambiguators.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RefinementPredicateOwnerDescriptor {
    pub owner: OwnerId,
    pub file: FileId,
    pub item_id: ErasedAstId,
    pub kind: RefinementPredicateOwnerKind,
}

/// Source descriptor for one function declared inside a top-level extern
/// block.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ExternFunctionOwnerDescriptor {
    pub owner: OwnerId,
    pub block_owner: OwnerId,
    pub file: FileId,
    pub block_item_id: ErasedAstId,
    pub item_id: ErasedAstId,
}

/// Direct top-level owner kinds indexed by `Phase1PackageScopes`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TopLevelOwnerKind {
    Function,
    Struct,
    Alias,
    Refined,
    Enum,
    Distinct,
    Resource,
    Trait,
    Impl,
    Const,
    Invariant,
    Effect,
    Interface,
    World,
    ExternBlock,
    Test,
    Property,
}

/// Source descriptor for one direct top-level HIR owner.
///
/// `item_id` is meaningful only with `file`; consumers must resolve it through
/// the current snapshot's `AstIdMap` before lowering. The canonical owner ID
/// was assigned during the same Phase 1 traversal that assigns disambiguators.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TopLevelOwnerDescriptor {
    pub owner: OwnerId,
    pub file: FileId,
    pub item_id: ErasedAstId,
    pub kind: TopLevelOwnerKind,
}

/// A finalized source-package scope that may be imported by a consumer.
///
/// The caller selects these scopes from the active direct package graph.
/// Artifact and WIT package scopes must not be represented by this type.
pub struct ForeignPackageScope<'a> {
    /// Versionless package identity used by `PKG_PATH`, such as
    /// `acme:collections`.
    pub visible_identity: &'a str,
    /// The source package's exact module topology.
    pub module_tree: &'a ModuleTree,
    /// The source package's finalized module members and canonical
    /// definition identities.
    pub scopes: &'a Phase1PackageScopes,
}

/// A graph-validated WIT view available in the active package closure.
///
/// Keep WIT scopes separate from [`ForeignPackageScope`]: a WIT package has
/// no source module tree or source-backed `Binding`s. For a generated view,
/// `source_def_paths` is the retained interner for the source package whose
/// interfaces appear in the view's canonical `origin_identity` values.
/// `directly_visible` distinguishes package identities that source code may
/// name from transitive views used only to replace re-exported source
/// interfaces with their owning package's generated view.
pub struct ForeignWitViewScope<'a> {
    pub visible_identity: &'a str,
    pub view: &'a WitView,
    pub source_def_paths: Option<&'a DefPathInterner>,
    pub directly_visible: bool,
}

/// A validated source scope retained only to distinguish omitted generated
/// interface members from genuinely unknown members.
///
/// These scopes do not make transitive package identities importable. They
/// only answer whether a member of a source interface replaced by a generated
/// WIT view exists in that interface's source package.
pub struct ForeignSourceMemberScope<'a> {
    pub module_tree: &'a ModuleTree,
    pub scopes: &'a Phase1PackageScopes,
}

/// Build context needed for Phase 1 checks whose rules depend on the artifact.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Phase1BuildContext {
    /// Whether the package whose scopes are collected is the root of the
    /// active package graph.
    ///
    /// Test dependency edges are available only for this package. This is
    /// independent of whether the current package is producing a core-module
    /// or test-build artifact.
    pub is_root_package: bool,
    /// Whether this is the root package of a core-module build.
    ///
    /// This is false for dependencies, component builds, native builds, and
    /// callers that do not yet provide artifact context.
    pub is_root_core_module_build: bool,
    /// Whether the artifact being checked is a test build.
    ///
    /// Test analysis validates `@export_name` targets for every Wasm target
    /// but does not define the package's core-module export namespace.
    pub is_test_build: bool,
    /// Whether this analysis includes tests and test-only dependency edges.
    ///
    /// This can be true for `sai check --tests`, which does not produce a
    /// test-build artifact.
    pub analyzes_tests: bool,
}

/// Snapshot and build metadata shared by one Phase-1 package collection.
pub struct Phase1CollectionConfig<'a> {
    pub snapshot: &'a sai_vfs::WorkspaceSnapshot,
    pub target_cfg: &'a TargetCfg,
    pub build_context: Phase1BuildContext,
}

impl Phase1PackageScopes {
    pub fn module(&self, id: super::ModuleId) -> Option<&Phase1ModuleScopes> {
        self.modules.get(id.raw() as usize)
    }
}

impl Phase1ModuleScopes {
    /// Names and source locations held only for diagnostic traversal.
    ///
    /// The unavailable source resolutions stay inside the resolver so callers
    /// cannot consume them as ordinary bindings.
    pub fn deferred_source_member_names(&self) -> impl Iterator<Item = (Symbol, Span)> + '_ {
        self.deferred_source_members
            .iter()
            .map(|(name, binding)| (*name, binding.name_span))
    }
}

/// Snapshot-bound inputs for one module whose top-level declarations have
/// already been target-filtered.
pub struct FilteredModule<'a> {
    pub filtered: &'a TargetFilterResult,
    pub ast_ids: &'a ast::AstIdMap,
    pub root: &'a SyntaxNode,
    pub source: &'a SourceFile,
    pub source_ref: SourceRef,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackageScopesError {
    PackageMismatch,
    MissingModuleInput(super::ModuleId),
    UnexpectedModuleInput(super::ModuleId),
    InvalidModuleInput(super::ModuleId),
    TooManyModules,
    MissingAstNode,
    MissingName,
    NameMismatch,
    InvalidSourceRange,
    Attribute(sai_hir::attrs::AttrValidationError),
    TargetFilter(sai_hir::item_tree::TargetFilterError),
    Package(PackageIdError),
    PackageKey(sai_vfs::PackageKeyError),
    DefPathValidation(DefPathError),
    Interner(InternError),
    Symbol(LookupError),
    InvalidModuleTree,
    InvalidCurrentModule,
    UnsupportedPackageKey,
    ForeignPackageScopeMismatch,
    DefPath(DefPathInternerError),
    TooManyDefinitions,
}

impl From<PackageIdError> for PackageScopesError {
    fn from(error: PackageIdError) -> Self {
        Self::Package(error)
    }
}

impl From<sai_vfs::PackageKeyError> for PackageScopesError {
    fn from(error: sai_vfs::PackageKeyError) -> Self {
        Self::PackageKey(error)
    }
}

impl From<LookupError> for PackageScopesError {
    fn from(error: LookupError) -> Self {
        Self::Symbol(error)
    }
}

impl From<InternError> for PackageScopesError {
    fn from(error: InternError) -> Self {
        Self::Interner(error)
    }
}

impl From<sai_hir::attrs::AttrValidationError> for PackageScopesError {
    fn from(error: sai_hir::attrs::AttrValidationError) -> Self {
        Self::Attribute(error)
    }
}

impl From<DefPathInternerError> for PackageScopesError {
    fn from(error: DefPathInternerError) -> Self {
        Self::DefPath(error)
    }
}

/// Collects Phase-1 module declarations without resolving imports.
///
/// Modules are visited in `ModuleId` order, then their item-tree entries in
/// source order. Diagnostics are sorted by source-relative path and byte
/// offset before returning. The `module_inputs` map must have one entry for
/// every module in `module_tree`; each entry must come from the same AST
/// snapshot as its item tree and source file. The session-owned `def_paths`
/// interner is supplied by the caller so returned IDs remain usable by later
/// HIR queries.
pub fn collect_phase1(
    module_tree: &super::ModuleTree,
    module_inputs: &BTreeMap<super::ModuleId, FilteredModule<'_>>,
    config: Phase1CollectionConfig<'_>,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
) -> Result<Phase1PackageScopes, PackageScopesError> {
    let Phase1CollectionConfig {
        snapshot,
        target_cfg,
        build_context,
    } = config;
    if module_tree.modules.len() > u32::MAX as usize {
        return Err(PackageScopesError::TooManyModules);
    }
    if def_paths.package() != module_tree.package {
        return Err(PackageScopesError::PackageMismatch);
    }

    let package_identity = packages.resolve(module_tree.package)?.to_string();
    let mut scopes = Vec::with_capacity(module_tree.modules.len());
    let mut interfaces = HashMap::new();
    let mut top_level_owners = Vec::new();
    let mut function_owners = Vec::new();
    let mut invariant_owners = Vec::new();
    let mut refinement_predicate_owners = Vec::new();
    let mut extern_function_owners = Vec::new();
    let mut diagnostics = Vec::new();
    let mut export_candidates = Vec::new();

    for (raw_module_id, module) in module_tree.modules.iter().enumerate() {
        let module_id = super::ModuleId::from_raw(
            u32::try_from(raw_module_id).map_err(|_| PackageScopesError::TooManyModules)?,
        );
        let input = module_inputs
            .get(&module_id)
            .ok_or(PackageScopesError::MissingModuleInput(module_id))?;
        validate_module_input(module_id, module.file, input, snapshot)?;

        let mut module_diagnostics = input.filtered.diagnostics.clone();
        let canonical_module_path = if build_context.is_root_core_module_build
            && !build_context.is_test_build
            && !build_context.analyzes_tests
        {
            canonical_module_path(module, symbols)?
        } else {
            String::new()
        };
        let module_path = module
            .path
            .iter()
            .copied()
            .map(|symbol| DisambiguatedDefPathData {
                data: DefPathData::Module(symbol),
                disambiguator: 0,
            })
            .collect::<Vec<_>>();
        let module_def_id = intern_module_def_path(
            module_tree.package,
            &module.path,
            packages,
            symbols,
            def_paths,
        )?;
        let mut module_disambiguators = HashMap::<DefPathData, u32>::new();
        let mut declared_locations = HashMap::<Symbol, Location>::new();
        let mut module_scopes = Phase1ModuleScopes {
            module_def_id,
            declared: HashMap::new(),
            members: HashMap::new(),
            deferred_source_members: HashMap::new(),
            withheld_public_imports: HashSet::new(),
            scope: HashMap::new(),
            imports: Vec::new(),
        };
        let mut test_names = BTreeMap::<String, Location>::new();

        for use_entry in &input.filtered.item_tree.uses {
            validate_export_name_on_use(
                &use_entry.raw_attrs,
                snapshot,
                &package_identity,
                symbols,
                &mut module_diagnostics,
            )?;
        }

        for entry in &input.filtered.item_tree.items {
            let validated_export_name = validate_export_name_tree(
                entry,
                true,
                input,
                snapshot,
                &package_identity,
                symbols,
                &mut module_diagnostics,
            )?;
            match entry.kind {
                ItemTreeKind::ExternBlock => {
                    let component = extern_block_component(entry, input, symbols)?;
                    let disambiguator =
                        next_disambiguator(&mut module_disambiguators, component.clone())?;
                    let block_id = intern_path(
                        module_tree.package,
                        &module_path,
                        component,
                        disambiguator,
                        packages,
                        symbols,
                        def_paths,
                    )?;
                    top_level_owners.push(TopLevelOwnerDescriptor {
                        owner: OwnerId { def_id: block_id },
                        file: module.file,
                        item_id: entry.ast_id,
                        kind: TopLevelOwnerKind::ExternBlock,
                    });
                    let mut child_disambiguators = HashMap::<DefPathData, u32>::new();
                    for child in &entry.children {
                        if child.kind != ItemTreeKind::ExternFn {
                            continue;
                        }
                        if !child_survives_target(child, input, target_cfg)? {
                            continue;
                        }
                        let component = DefPathData::ValueNs(child.name);
                        let disambiguator =
                            next_disambiguator(&mut child_disambiguators, component.clone())?;
                        let child_id = def_paths
                            .intern_children(block_id, &[(component, disambiguator)])?
                            .into_iter()
                            .next()
                            .ok_or(PackageScopesError::MissingAstNode)?;
                        extern_function_owners.push(ExternFunctionOwnerDescriptor {
                            owner: OwnerId { def_id: child_id },
                            block_owner: OwnerId { def_id: block_id },
                            file: module.file,
                            block_item_id: entry.ast_id,
                            item_id: child.ast_id,
                        });
                        bind_declaration(
                            child,
                            DefKind::ExternFn,
                            child_id,
                            input,
                            &package_identity,
                            def_paths,
                            &mut module_scopes,
                            &mut declared_locations,
                            &mut module_diagnostics,
                            symbols,
                            Visibility::Private,
                        )?;
                    }
                }
                ItemTreeKind::Test | ItemTreeKind::Property => {
                    if let Some(owner) = collect_test_name(
                        entry,
                        &module_path,
                        module_tree.package,
                        input,
                        &mut module_disambiguators,
                        &mut test_names,
                        &mut module_diagnostics,
                        &package_identity,
                        packages,
                        symbols,
                        def_paths,
                    )? {
                        top_level_owners.push(TopLevelOwnerDescriptor {
                            owner,
                            file: module.file,
                            item_id: entry.ast_id,
                            kind: match entry.kind {
                                ItemTreeKind::Test => TopLevelOwnerKind::Test,
                                ItemTreeKind::Property => TopLevelOwnerKind::Property,
                                _ => unreachable!("only test and property entries are collected"),
                            },
                        });
                    }
                }
                ItemTreeKind::Impl => {
                    let component = DefPathData::Impl {
                        header_hash: entry.header_hash.ok_or(PackageScopesError::NameMismatch)?,
                    };
                    let disambiguator =
                        next_disambiguator(&mut module_disambiguators, component.clone())?;
                    let local_def_id = intern_path(
                        module_tree.package,
                        &module_path,
                        component,
                        disambiguator,
                        packages,
                        symbols,
                        def_paths,
                    )?;
                    top_level_owners.push(TopLevelOwnerDescriptor {
                        owner: OwnerId {
                            def_id: local_def_id,
                        },
                        file: module.file,
                        item_id: entry.ast_id,
                        kind: TopLevelOwnerKind::Impl,
                    });
                }
                ItemTreeKind::Invariant => {
                    let component = DefPathData::Invariant(entry.name);
                    let disambiguator =
                        next_disambiguator(&mut module_disambiguators, component.clone())?;
                    let local_def_id = intern_path(
                        module_tree.package,
                        &module_path,
                        component,
                        disambiguator,
                        packages,
                        symbols,
                        def_paths,
                    )?;
                    invariant_owners.push(InvariantOwnerDescriptor {
                        owner: OwnerId {
                            def_id: local_def_id,
                        },
                        file: module.file,
                        item_id: entry.ast_id,
                    });
                    top_level_owners.push(TopLevelOwnerDescriptor {
                        owner: OwnerId {
                            def_id: local_def_id,
                        },
                        file: module.file,
                        item_id: entry.ast_id,
                        kind: TopLevelOwnerKind::Invariant,
                    });
                }
                _ => {
                    let Some((kind, component)) = binding_identity(entry.kind, entry.name) else {
                        continue;
                    };
                    let disambiguator =
                        next_disambiguator(&mut module_disambiguators, component.clone())?;
                    let local_def_id = intern_path(
                        module_tree.package,
                        &module_path,
                        component,
                        disambiguator,
                        packages,
                        symbols,
                        def_paths,
                    )?;
                    if let Some(owner_kind) = top_level_owner_kind(entry.kind) {
                        top_level_owners.push(TopLevelOwnerDescriptor {
                            owner: OwnerId {
                                def_id: local_def_id,
                            },
                            file: module.file,
                            item_id: entry.ast_id,
                            kind: owner_kind,
                        });
                    }
                    if entry.kind == ItemTreeKind::Function {
                        function_owners.push(FunctionOwnerDescriptor {
                            owner: OwnerId {
                                def_id: local_def_id,
                            },
                            file: module.file,
                            item_id: entry.ast_id,
                        });
                    }
                    let refinement_kind = match entry.kind {
                        ItemTreeKind::Refined => Some(RefinementPredicateOwnerKind::Refined),
                        ItemTreeKind::Distinct => {
                            let syntax = resolve_entry_syntax(entry, input)?;
                            let declaration = ast::DistinctDecl::cast(syntax)
                                .ok_or(PackageScopesError::NameMismatch)?;
                            declaration
                                .refinement()
                                .is_some()
                                .then_some(RefinementPredicateOwnerKind::Distinct)
                        }
                        _ => None,
                    };
                    if let Some(kind) = refinement_kind {
                        refinement_predicate_owners.push(RefinementPredicateOwnerDescriptor {
                            owner: OwnerId {
                                def_id: local_def_id,
                            },
                            file: module.file,
                            item_id: entry.ast_id,
                            kind,
                        });
                    }
                    if entry.kind == ItemTreeKind::Interface {
                        let interface_scope = collect_interface_members(
                            entry,
                            local_def_id,
                            input,
                            target_cfg,
                            &package_identity,
                            &mut module_diagnostics,
                            symbols,
                            def_paths,
                        )?;
                        interfaces.insert(local_def_id.to_def_id(), interface_scope);
                    }
                    if entry.kind == ItemTreeKind::Interface
                        && interface_conflicts_with_module_file(module, entry.name, symbols)?
                    {
                        let name = symbols.resolve(entry.name)?;
                        let (_, location) = declaration_name_location(entry, input)?;
                        diagnostics.push(declaration_diagnostic(
                            Code::ModuleInterfaceConflict,
                            format!(
                                "interface `{name}` conflicts with a module file at the same path"
                            ),
                            "conflicting interface",
                            location,
                            &package_identity,
                        ));
                    }
                    if build_context.is_root_core_module_build
                        && !build_context.is_test_build
                        && !build_context.analyzes_tests
                        && entry.kind == ItemTreeKind::Function
                        && entry.vis == Visibility::Export
                        && let Some(candidate) = collect_export_candidate(
                            entry,
                            local_def_id,
                            &canonical_module_path,
                            input,
                            symbols,
                            validated_export_name,
                        )?
                    {
                        export_candidates.push(candidate);
                    }
                    bind_declaration(
                        entry,
                        kind,
                        local_def_id,
                        input,
                        &package_identity,
                        def_paths,
                        &mut module_scopes,
                        &mut declared_locations,
                        &mut module_diagnostics,
                        symbols,
                        entry.vis,
                    )?;
                }
            }
        }
        module_diagnostics.sort_by_key(|diagnostic| {
            diagnostic
                .primary()
                .map(|primary| primary.span.range.start().raw())
                .unwrap_or(u32::MAX)
        });
        module_scopes.members = module_scopes.declared.clone();
        module_scopes.scope = module_scopes.declared.clone();
        diagnostics.extend(module_diagnostics);
        scopes.push(module_scopes);
    }

    for module_id in module_inputs.keys() {
        if module_id.raw() as usize >= module_tree.modules.len() {
            return Err(PackageScopesError::UnexpectedModuleInput(*module_id));
        }
    }

    let exports = collect_exports(
        export_candidates,
        snapshot,
        &package_identity,
        &mut diagnostics,
    )?;
    diagnostics.sort_by(|left, right| match (left.primary(), right.primary()) {
        (Some(left), Some(right)) => left
            .file
            .path
            .as_bytes()
            .cmp(right.file.path.as_bytes())
            .then_with(|| left.span.range.start().cmp(&right.span.range.start())),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });

    Ok(Phase1PackageScopes {
        modules: scopes,
        interfaces,
        exports,
        top_level_owners,
        function_owners,
        invariant_owners,
        refinement_predicate_owners,
        extern_function_owners,
        diagnostics,
    })
}

fn validate_foreign_package_scopes(
    foreign_scopes: &[ForeignPackageScope<'_>],
    packages: &PackageInterner,
) -> Result<(), PackageScopesError> {
    let mut identities = HashSet::with_capacity(foreign_scopes.len());
    for foreign in foreign_scopes {
        if foreign.module_tree.modules.len() != foreign.scopes.modules.len() {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
        let spelling = packages.resolve(foreign.module_tree.package)?;
        let key = PackageKey::new(spelling.to_string()).map_err(PackageScopesError::PackageKey)?;
        let identity = key
            .as_str()
            .split_once('#')
            .map_or(key.as_str(), |(identity, _)| identity);
        if identity.starts_with("wit:")
            || identity != foreign.visible_identity
            || !identities.insert(foreign.visible_identity)
        {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
    }
    Ok(())
}

fn validate_unavailable_wit_identities(
    unavailable_identities: &[String],
    _foreign_scopes: &[ForeignPackageScope<'_>],
    foreign_wit_views: &[ForeignWitViewScope<'_>],
) -> Result<(), PackageScopesError> {
    let mut identities = HashSet::with_capacity(unavailable_identities.len());
    for identity in unavailable_identities {
        let key =
            PackageKey::new(format!("{identity}#1")).map_err(PackageScopesError::PackageKey)?;
        let canonical_identity = key
            .as_str()
            .split_once('#')
            .map_or(key.as_str(), |(identity, _)| identity);
        if canonical_identity != identity
            || !identities.insert(identity.as_str())
            || foreign_wit_views
                .iter()
                .any(|foreign| foreign.visible_identity == identity)
        {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
    }
    Ok(())
}

fn validate_foreign_source_member_scopes(
    source_scopes: &[ForeignSourceMemberScope<'_>],
    packages: &PackageInterner,
) -> Result<(), PackageScopesError> {
    let mut package_ids = HashSet::with_capacity(source_scopes.len());
    for source in source_scopes {
        let package = source.module_tree.package;
        packages.resolve(package)?;
        if !package_ids.insert(package)
            || source.module_tree.modules.is_empty()
            || source.module_tree.modules.len() != source.scopes.modules.len()
            || source
                .scopes
                .modules
                .iter()
                .any(|module| module.module_def_id.package() != package)
            || source
                .scopes
                .interfaces
                .keys()
                .any(|interface| interface.package != package)
        {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
    }
    Ok(())
}

fn validate_foreign_wit_views(
    wit_views: &[ForeignWitViewScope<'_>],
    packages: &PackageInterner,
    symbols: &Interner,
) -> Result<(), PackageScopesError> {
    let mut identities = HashSet::with_capacity(wit_views.len());
    for scope in wit_views {
        if !identities.insert(scope.visible_identity) {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
        let view_package = packages.resolve(scope.view.package)?;
        if view_package.as_ref() != scope.view.unit.stable_key() {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
        let unit_identity = scope
            .view
            .unit
            .canonical_name()
            .split_once('@')
            .map(|(identity, _)| identity)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        if unit_identity != scope.visible_identity {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }

        match scope.view.unit.kind() {
            WitUnitKind::Generated { package } => {
                if package_identity(package, packages)? != scope.visible_identity {
                    return Err(PackageScopesError::ForeignPackageScopeMismatch);
                }
                let has_origins = scope.view.interfaces.values().any(|interface| {
                    interface.origin.is_some() || interface.origin_identity.is_some()
                });
                if has_origins && scope.source_def_paths.is_none() {
                    return Err(PackageScopesError::ForeignPackageScopeMismatch);
                }
                if let Some(source_def_paths) = scope.source_def_paths
                    && source_def_paths.package() != package
                {
                    return Err(PackageScopesError::ForeignPackageScopeMismatch);
                }
                if has_origins {
                    for interface in scope.view.interfaces.values() {
                        match (interface.origin, interface.origin_identity.as_ref()) {
                            (Some(origin), Some(expected)) => {
                                if &generated_origin_identity(origin, scope, packages, symbols)?
                                    != expected
                                {
                                    return Err(PackageScopesError::ForeignPackageScopeMismatch);
                                }
                            }
                            (None, None) => {}
                            (Some(_), None) | (None, Some(_)) => {
                                return Err(PackageScopesError::ForeignPackageScopeMismatch);
                            }
                        }
                    }
                }
            }
            WitUnitKind::Dir { package } => {
                if scope.source_def_paths.is_some()
                    || package_identity(package, packages)? != scope.visible_identity
                {
                    return Err(PackageScopesError::ForeignPackageScopeMismatch);
                }
            }
            WitUnitKind::Wasi { .. } => {
                if scope.source_def_paths.is_some() {
                    return Err(PackageScopesError::ForeignPackageScopeMismatch);
                }
            }
        }
    }
    Ok(())
}

fn package_identity(
    package: PackageId,
    packages: &PackageInterner,
) -> Result<String, PackageScopesError> {
    let key = PackageKey::new(packages.resolve(package)?.to_string())
        .map_err(PackageScopesError::PackageKey)?;
    Ok(key
        .as_str()
        .split_once('#')
        .map_or(key.as_str(), |(identity, _)| identity)
        .to_owned())
}

/// Resolves package-local use aliases and item imports.
///
/// Local module and interface targets have member lookup; module `pub use`
/// declarations can re-export members from either target. Foreign item tables
/// are retained as deferred import records. The target-diagnostic pass owns
/// unknown/current-module errors. Foreign package classification is owned by
/// the declared requirements and target configuration; the driver validates
/// that its active graph agrees with those inputs before calling this pass.
pub fn collect_local_module_alias_bindings(
    module_tree: &ModuleTree,
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
    requirements: Option<&[PackageUseRequirement]>,
    target_cfg: &TargetCfg,
    analyzes_tests: bool,
    is_root_package: bool,
) -> Result<Vec<Diagnostic>, PackageScopesError> {
    collect_module_alias_bindings_with_foreign_scopes(
        module_tree,
        module_inputs,
        scopes,
        packages,
        symbols,
        def_paths,
        requirements,
        target_cfg,
        analyzes_tests,
        is_root_package,
        &[],
    )
}

/// Resolves local imports and imports from selected active source dependencies.
///
/// `foreign_scopes` must contain only source-package scopes for exact active
/// direct dependency edges of this package. Dependencies must have completed
/// Phase 2 before this function is called, so their `members` maps are final.
/// The caller remains responsible for validating that the scopes agree with
/// the package graph and manifest requirements.
pub fn collect_module_alias_bindings_with_foreign_scopes(
    module_tree: &ModuleTree,
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
    requirements: Option<&[PackageUseRequirement]>,
    target_cfg: &TargetCfg,
    analyzes_tests: bool,
    is_root_package: bool,
    foreign_scopes: &[ForeignPackageScope<'_>],
) -> Result<Vec<Diagnostic>, PackageScopesError> {
    collect_module_alias_bindings_with_foreign_wit_views(
        module_tree,
        module_inputs,
        scopes,
        packages,
        symbols,
        def_paths,
        requirements,
        target_cfg,
        analyzes_tests,
        is_root_package,
        foreign_scopes,
        &[],
    )
}

/// Resolves local imports and imports from active source or WIT dependencies.
///
/// `foreign_scopes` retains the source-only contract of the legacy entrypoint.
/// `foreign_wit_views` contains distinct graph-validated WIT views. Generated
/// views carry the source package interner needed to compare source interfaces
/// with canonical `origin_identity` values.
#[allow(clippy::too_many_arguments)]
pub fn collect_module_alias_bindings_with_foreign_wit_views(
    module_tree: &ModuleTree,
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
    requirements: Option<&[PackageUseRequirement]>,
    target_cfg: &TargetCfg,
    analyzes_tests: bool,
    is_root_package: bool,
    foreign_scopes: &[ForeignPackageScope<'_>],
    foreign_wit_views: &[ForeignWitViewScope<'_>],
) -> Result<Vec<Diagnostic>, PackageScopesError> {
    collect_module_alias_bindings_with_foreign_wit_views_and_unavailable_identities(
        module_tree,
        module_inputs,
        scopes,
        packages,
        symbols,
        def_paths,
        requirements,
        target_cfg,
        analyzes_tests,
        is_root_package,
        foreign_scopes,
        foreign_wit_views,
        &[],
    )
}

/// Resolves local imports and imports from active source or WIT dependencies.
///
/// `foreign_scopes` and `foreign_wit_views` describe available validated
/// dependencies. `unavailable_wit_identities` names direct WIT dependencies
/// whose active producer or package loading failed semantically. Imports from
/// those dependencies remain deferred so a failed producer does not look like
/// an unsupported dependency feature.
#[allow(clippy::too_many_arguments)]
pub fn collect_module_alias_bindings_with_foreign_wit_views_and_unavailable_identities(
    module_tree: &ModuleTree,
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
    requirements: Option<&[PackageUseRequirement]>,
    target_cfg: &TargetCfg,
    analyzes_tests: bool,
    is_root_package: bool,
    foreign_scopes: &[ForeignPackageScope<'_>],
    foreign_wit_views: &[ForeignWitViewScope<'_>],
    unavailable_wit_identities: &[String],
) -> Result<Vec<Diagnostic>, PackageScopesError> {
    collect_module_alias_bindings_with_foreign_wit_views_unavailable_and_source_scopes(
        module_tree,
        module_inputs,
        scopes,
        packages,
        symbols,
        def_paths,
        requirements,
        target_cfg,
        analyzes_tests,
        is_root_package,
        foreign_scopes,
        foreign_wit_views,
        unavailable_wit_identities,
        &[],
    )
}

/// Resolves imports with the validated source-scope closure used by
/// Generated-view omission checks.
#[allow(clippy::too_many_arguments)]
pub fn collect_module_alias_bindings_with_foreign_wit_views_unavailable_and_source_scopes(
    module_tree: &ModuleTree,
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
    requirements: Option<&[PackageUseRequirement]>,
    target_cfg: &TargetCfg,
    analyzes_tests: bool,
    is_root_package: bool,
    foreign_scopes: &[ForeignPackageScope<'_>],
    foreign_wit_views: &[ForeignWitViewScope<'_>],
    unavailable_wit_identities: &[String],
    foreign_source_member_scopes: &[ForeignSourceMemberScope<'_>],
) -> Result<Vec<Diagnostic>, PackageScopesError> {
    if module_tree.modules.len() != scopes.modules.len()
        || def_paths.package() != module_tree.package
    {
        return Err(PackageScopesError::PackageMismatch);
    }
    validate_foreign_package_scopes(foreign_scopes, packages)?;
    validate_foreign_wit_views(foreign_wit_views, packages, symbols)?;
    validate_unavailable_wit_identities(
        unavailable_wit_identities,
        foreign_scopes,
        foreign_wit_views,
    )?;
    validate_foreign_source_member_scopes(foreign_source_member_scopes, packages)?;
    if module_tree.modules.is_empty() {
        return Ok(Vec::new());
    }

    let package_key_spelling = packages.resolve(module_tree.package)?;
    let package_key = PackageKey::new(package_key_spelling.to_string())
        .map_err(PackageScopesError::PackageKey)?;
    let package_identity = package_key_spelling.to_string();
    let current_package_identity = package_key
        .as_str()
        .split_once('#')
        .map_or(package_key.as_str(), |(identity, _)| identity);
    if foreign_scopes
        .iter()
        .any(|foreign| foreign.visible_identity == current_package_identity)
        || foreign_wit_views
            .iter()
            .any(|foreign| foreign.visible_identity == current_package_identity)
        || unavailable_wit_identities
            .iter()
            .any(|identity| identity == current_package_identity)
    {
        return Err(PackageScopesError::ForeignPackageScopeMismatch);
    }
    let module_def_ids = scopes
        .modules
        .iter()
        .map(|module| module.module_def_id)
        .collect::<Vec<_>>();
    let mut diagnostics = Vec::new();
    let mut pending_items = Vec::new();
    let mut reported_shadowed_interfaces = HashSet::new();

    for raw_module_id in 0..module_tree.modules.len() {
        let module_id = ModuleId::from_raw(
            u32::try_from(raw_module_id).map_err(|_| PackageScopesError::TooManyModules)?,
        );
        let input = module_inputs
            .get(&module_id)
            .ok_or(PackageScopesError::MissingModuleInput(module_id))?;

        for entry in &input.filtered.item_tree.uses {
            let Some((path_range, has_error)) =
                crate::use_target_diagnostics::use_package_path_range(entry, input)?
            else {
                if entry.is_pub && !entry.has_items {
                    let use_range = use_declaration_range(entry, input)?;
                    diagnostics.push(pub_use_without_items_diagnostic(
                        source_location(input, use_range)?,
                        &package_identity,
                    ));
                }
                continue;
            };
            let raw_package_identity = entry
                .pkg_path
                .split_once('/')
                .map_or(entry.pkg_path.as_str(), |(identity, _)| identity);
            let raw_requirement = (!has_error)
                .then(|| {
                    find_package_use_requirement(
                        requirements,
                        raw_package_identity,
                        current_package_identity,
                    )
                })
                .flatten();
            let test_only = raw_requirement.is_some_and(|requirement| requirement.test);
            if test_only && entry.is_pub {
                diagnostics.push(test_dependency_outside_test_diagnostic(
                    source_location(input, path_range)?,
                    raw_package_identity,
                    &package_identity,
                ));
            }
            if entry.is_pub && !entry.has_items {
                diagnostics.push(pub_use_without_items_diagnostic(
                    source_location(input, path_range)?,
                    &package_identity,
                ));
                continue;
            }
            if has_error {
                continue;
            }
            let parsed = match parse_use_path(entry, symbols) {
                Ok(parsed) => parsed,
                Err(UsePathError::Intern(error)) => {
                    return Err(PackageScopesError::Interner(error));
                }
                Err(_) => continue,
            };
            let requirement = find_package_use_requirement(
                requirements,
                &parsed.package_identity,
                current_package_identity,
            );
            let test_only = requirement.is_some_and(|requirement| requirement.test);
            let inactive_targets = requirement
                .filter(|requirement| !requirement.test || analyzes_tests)
                .and_then(|requirement| requirement.only.as_ref())
                .filter(|targets| {
                    !targets
                        .iter()
                        .any(|target| target == target_cfg.target_name())
                });
            let test_dependency_unavailable = test_only && analyzes_tests && !is_root_package;
            let is_current_package = parsed.package_identity == current_package_identity;
            let is_known_toolchain_package = matches!(
                parsed.package_identity.as_str(),
                "sai:core"
                    | "sai:alloc"
                    | "wasi:cli"
                    | "wasi:clocks"
                    | "wasi:filesystem"
                    | "wasi:http"
                    | "wasi:io"
                    | "wasi:random"
                    | "wasi:sockets"
            );
            let foreign_wit_view_index = foreign_wit_views.iter().position(|foreign| {
                foreign.directly_visible && foreign.visible_identity == parsed.package_identity
            });
            let foreign_source_scope_index = foreign_scopes
                .iter()
                .position(|foreign| foreign.visible_identity == parsed.package_identity);
            let unavailable_wit_view = unavailable_wit_identities
                .iter()
                .any(|identity| identity == &parsed.package_identity);
            let foreign_classification = if !is_current_package {
                if inactive_targets.is_some() {
                    Some((
                        PendingItemTarget::Inactive,
                        inactive_targets.map(|targets| targets.as_ref()),
                    ))
                } else if foreign_wit_view_index.is_some() || foreign_source_scope_index.is_some() {
                    // The view list is supplied from the validated active
                    // package graph. Embedded WASI units need no manifest
                    // requirement; package views are checked by the caller.
                    Some((PendingItemTarget::StageGated, None))
                } else if unavailable_wit_view {
                    Some((PendingItemTarget::Deferred, None))
                } else if !is_known_toolchain_package {
                    requirements.map(|_| match requirement {
                        None => (PendingItemTarget::UnknownPackage, None),
                        Some(_) => (PendingItemTarget::StageGated, None),
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let binding_name = match derive_use_binding_name(entry, symbols) {
                Ok(binding_name) => binding_name,
                Err(UseBindingNameError::Intern(error)) => {
                    return Err(PackageScopesError::Interner(error));
                }
                Err(UseBindingNameError::Symbol(error)) => {
                    return Err(PackageScopesError::Symbol(error));
                }
                Err(UseBindingNameError::Path(UsePathError::Intern(error))) => {
                    return Err(PackageScopesError::Interner(error));
                }
                Err(
                    UseBindingNameError::Path(_)
                    | UseBindingNameError::MissingSymbol
                    | UseBindingNameError::MalformedParsedPath,
                ) => None,
            };

            let (target_res, target) = if test_only && !analyzes_tests {
                (None, PendingItemTarget::TestOnly)
            } else if test_dependency_unavailable {
                diagnostics.push(test_dependency_unavailable_diagnostic(
                    source_location(input, path_range)?,
                    &parsed.package_identity,
                    &package_identity,
                ));
                (None, PendingItemTarget::Unavailable)
            } else if test_only && let Some(targets) = inactive_targets {
                diagnostics.push(inactive_dependency_diagnostic(
                    source_location(input, path_range)?,
                    &parsed.package_identity,
                    target_cfg.target_name(),
                    targets,
                    &package_identity,
                ));
                (None, PendingItemTarget::Inactive)
            } else if let Some((foreign_target, allowed_targets)) = foreign_classification {
                let mut resolved_foreign_target = None;
                match foreign_target {
                    PendingItemTarget::Inactive => {
                        let targets =
                            allowed_targets.ok_or(PackageScopesError::InvalidModuleTree)?;
                        diagnostics.push(inactive_dependency_diagnostic(
                            source_location(input, path_range)?,
                            &parsed.package_identity,
                            target_cfg.target_name(),
                            targets,
                            &package_identity,
                        ));
                    }
                    PendingItemTarget::StageGated => {
                        let generated_wit_view = foreign_wit_view_index
                            .and_then(|index| {
                                foreign_wit_views.get(index).map(|scope| (index, scope))
                            })
                            .filter(|(_, scope)| {
                                matches!(scope.view.unit.kind(), WitUnitKind::Generated { .. })
                            });
                        let generated_wit_world = if let (Some((_, scope)), [world_name]) =
                            (generated_wit_view, parsed.segments.as_slice())
                        {
                            let requested_name =
                                canonical_wit_path_name(&symbols.resolve(*world_name)?);
                            view_has_wit_path_world(scope.view, &requested_name)
                        } else {
                            false
                        };
                        let active_wit_view = foreign_wit_view_index
                            .and_then(|index| {
                                foreign_wit_views.get(index).map(|view| (index, view))
                            })
                            .filter(|(_, scope)| {
                                !matches!(scope.view.unit.kind(), WitUnitKind::Generated { .. })
                            });
                        if generated_wit_world {
                            diagnostics.push(use_binding_diagnostic(
                                Code::InvalidUseTarget,
                                Severity::Error,
                                format!(
                                    "`{}` names a WIT world, which cannot be imported with `use`",
                                    entry.pkg_path
                                ),
                                "WIT world",
                                source_location(input, path_range)?,
                                &package_identity,
                            ));
                            resolved_foreign_target = Some((None, PendingItemTarget::Unavailable));
                        } else if let Some((view_index, wit_scope)) = active_wit_view {
                            let view = wit_scope.view;
                            let target_location = source_location(input, path_range)?;
                            let resolved = match parsed.segments.as_slice() {
                                [] => {
                                    diagnostics.push(use_binding_diagnostic(
                                        Code::InvalidUseTarget,
                                        Severity::Error,
                                        format!(
                                            "`{}` does not name an importable WIT interface",
                                            entry.pkg_path
                                        ),
                                        "invalid use target",
                                        target_location.clone(),
                                        &package_identity,
                                    ));
                                    (None, PendingItemTarget::Unavailable)
                                }
                                [interface_name] => {
                                    let requested_name = symbols.resolve(*interface_name)?;
                                    let requested_name = canonical_wit_path_name(&requested_name);
                                    if let Some(interface) =
                                        view_interface_by_wit_path_name(view, &requested_name)
                                    {
                                        (
                                            Some(Res::Def(DefKind::Interface, interface.def)),
                                            PendingItemTarget::WitInterface {
                                                view_index,
                                                interface: interface.def,
                                                source_interface: None,
                                            },
                                        )
                                    } else if view_has_wit_path_world(view, &requested_name) {
                                        diagnostics.push(use_binding_diagnostic(
                                            Code::InvalidUseTarget,
                                            Severity::Error,
                                            format!(
                                                "`{}` names a WIT world, which cannot be imported with `use`",
                                                entry.pkg_path
                                            ),
                                            "WIT world",
                                            target_location,
                                            &package_identity,
                                        ));
                                        (None, PendingItemTarget::Unavailable)
                                    } else {
                                        diagnostics.push(unknown_wit_item_diagnostic(
                                            &parsed,
                                            view,
                                            target_location,
                                            &package_identity,
                                            symbols,
                                        )?);
                                        (None, PendingItemTarget::Unavailable)
                                    }
                                }
                                _ => {
                                    diagnostics.push(
                                        crate::use_target_diagnostics::unknown_module_diagnostic(
                                            entry,
                                            &parsed,
                                            Vec::new(),
                                            Vec::new(),
                                            source_location(input, path_range)?,
                                            &package_identity,
                                            symbols,
                                        )?,
                                    );
                                    (None, PendingItemTarget::Unavailable)
                                }
                            };
                            resolved_foreign_target = Some(resolved);
                        } else if let Some((package_scope_index, foreign)) =
                            foreign_scopes.iter().enumerate().find(|(_, foreign)| {
                                foreign.visible_identity == parsed.package_identity
                            })
                        {
                            match resolve_foreign_module_target(
                                foreign.module_tree,
                                &parsed.segments,
                                symbols,
                            ) {
                                Ok(target_module) => {
                                    let target_scope = foreign
                                        .scopes
                                        .modules
                                        .get(target_module.raw() as usize)
                                        .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
                                    resolved_foreign_target = Some((
                                        Some(Res::Def(
                                            DefKind::Module,
                                            target_scope.module_def_id.to_def_id(),
                                        )),
                                        PendingItemTarget::ForeignModule {
                                            package_scope_index,
                                            module: target_module,
                                        },
                                    ));
                                }
                                Err(ModuleTargetError::UnknownModule {
                                    matched_prefix,
                                    module_candidates,
                                }) => {
                                    let generated_wit_view = foreign_wit_view_index
                                        .and_then(|index| {
                                            foreign_wit_views.get(index).map(|scope| (index, scope))
                                        })
                                        .filter(|(_, scope)| {
                                            matches!(
                                                scope.view.unit.kind(),
                                                WitUnitKind::Generated { .. }
                                            )
                                        });
                                    let source_interface = if let Some(source_interface) =
                                        foreign_interface(foreign, &parsed)
                                    {
                                        Some(source_interface)
                                    } else if let Some((_, view_scope)) = generated_wit_view {
                                        foreign_interface_by_generated_wit_path(
                                            foreign, &parsed, view_scope, packages, symbols,
                                        )?
                                    } else {
                                        None
                                    };
                                    if let Some((interface_visibility, interface_def)) =
                                        source_interface
                                    {
                                        if interface_visibility == Visibility::Private {
                                            diagnostics.push(use_binding_diagnostic(
                                                Code::PrivateItem,
                                                Severity::Error,
                                                format!(
                                                    "interface target in `{}` is not visible from this package",
                                                    parsed.package_identity
                                                ),
                                                "private interface",
                                                source_location(input, path_range)?,
                                                &package_identity,
                                            ));
                                            resolved_foreign_target =
                                                Some((None, PendingItemTarget::Unavailable));
                                        } else if let Some((view_index, view_scope)) =
                                            generated_view_for_source_interface(
                                                foreign_wit_views,
                                                &parsed.package_identity,
                                                interface_def,
                                            )
                                        {
                                            let has_origins =
                                                view_scope.view.interfaces.values().any(
                                                    |interface| interface.origin_identity.is_some(),
                                                );
                                            let matching_interface = if has_origins {
                                                let origin = generated_origin_identity(
                                                    interface_def,
                                                    view_scope,
                                                    packages,
                                                    symbols,
                                                )?;
                                                view_scope.view.interfaces.values().find(
                                                    |interface| {
                                                        interface.origin_identity.as_ref()
                                                            == Some(&origin)
                                                    },
                                                )
                                            } else {
                                                None
                                            };
                                            if let Some(interface) = matching_interface {
                                                resolved_foreign_target = Some((
                                                    Some(Res::Def(
                                                        DefKind::Interface,
                                                        interface.def,
                                                    )),
                                                    PendingItemTarget::WitInterface {
                                                        view_index,
                                                        interface: interface.def,
                                                        source_interface: Some(interface_def),
                                                    },
                                                ));
                                            } else if !view_scope.view.complete {
                                                // A partial view may have
                                                // omitted this source
                                                // interface from its
                                                // projection. Keep the
                                                // re-export deferred until
                                                // the producer is complete.
                                                resolved_foreign_target =
                                                    Some((None, PendingItemTarget::Deferred));
                                            } else {
                                                // The source interface was
                                                // omitted from the generated
                                                // view owned by its package.
                                                // Its errors belong there.
                                                resolved_foreign_target = Some((
                                                    Some(Res::Err),
                                                    PendingItemTarget::Unavailable,
                                                ));
                                            }
                                        } else if interface_def.package
                                            != foreign.module_tree.package
                                            && (!foreign_wit_views.is_empty()
                                                || !unavailable_wit_identities.is_empty())
                                        {
                                            // The source package publicly
                                            // re-exported an interface from a
                                            // transitive dependency whose
                                            // generated view is unavailable.
                                            resolved_foreign_target =
                                                Some((None, PendingItemTarget::Deferred));
                                        } else if unavailable_wit_view {
                                            // Keep source modules and their
                                            // declarations usable while a
                                            // failed Generated producer
                                            // prevents interface replacement.
                                            resolved_foreign_target =
                                                Some((None, PendingItemTarget::Deferred));
                                        } else {
                                            diagnostics.push(
                                                stage_feature_not_implemented_diagnostic(
                                                    4,
                                                    "interfaces",
                                                    &parsed.package_identity,
                                                    source_location(input, path_range)?,
                                                    &package_identity,
                                                ),
                                            );
                                            resolved_foreign_target =
                                                Some((None, PendingItemTarget::Unavailable));
                                        }
                                    } else {
                                        // The active source module tree is
                                        // authoritative for source-module
                                        // targets even when its generated WIT
                                        // view is unavailable. Known source
                                        // interfaces were handled above; an
                                        // unavailable view must not hide an
                                        // exact miss in the captured module
                                        // tree.
                                        diagnostics.push(
                                            crate::use_target_diagnostics::unknown_module_diagnostic(
                                                entry,
                                                &parsed,
                                                matched_prefix,
                                                module_candidates,
                                                source_location(input, path_range)?,
                                                &package_identity,
                                                symbols,
                                            )?,
                                        );
                                        resolved_foreign_target =
                                            Some((None, PendingItemTarget::Unavailable));
                                    }
                                }
                                Err(ModuleTargetError::MissingRootModule) => {
                                    resolved_foreign_target =
                                        Some((None, PendingItemTarget::Unavailable));
                                }
                                Err(ModuleTargetError::Symbol(error)) => {
                                    return Err(PackageScopesError::Symbol(error));
                                }
                                Err(ModuleTargetError::InvalidModuleTree) => {
                                    return Err(PackageScopesError::InvalidModuleTree);
                                }
                                Err(
                                    ModuleTargetError::InvalidCurrentModule
                                    | ModuleTargetError::UseOfCurrentModule(_),
                                ) => return Err(PackageScopesError::InvalidModuleTree),
                            }
                        } else {
                            let identity_range =
                                use_package_identity_range(path_range, &parsed.package_identity)?;
                            diagnostics.push(dependency_feature_not_implemented_diagnostic(
                                source_location(input, identity_range)?,
                                &parsed.package_identity,
                                &package_identity,
                            ));
                        }
                    }
                    PendingItemTarget::Deferred => {
                        resolved_foreign_target = Some((None, PendingItemTarget::Deferred));
                    }
                    PendingItemTarget::UnknownPackage => {
                        let identity_range =
                            use_package_identity_range(path_range, &parsed.package_identity)?;
                        let candidates = requirements
                            .map(|requirements| {
                                package_identity_candidates(requirements, &parsed.package_identity)
                            })
                            .unwrap_or_default();
                        diagnostics.push(unknown_package_diagnostic(
                            source_location(input, identity_range)?,
                            &parsed.package_identity,
                            &candidates,
                            &package_identity,
                        ));
                    }
                    _ => return Err(PackageScopesError::InvalidModuleTree),
                }
                resolved_foreign_target.unwrap_or((None, foreign_target))
            } else {
                match resolve_parsed_use_target(
                    &parsed,
                    &package_key,
                    packages,
                    module_id,
                    module_tree,
                    symbols,
                ) {
                    Ok(UseTarget::LocalModule(target)) => {
                        let target_def_id = module_def_ids
                            .get(target.raw() as usize)
                            .ok_or(PackageScopesError::MissingModuleInput(target))?;
                        (
                            Some(Res::Def(DefKind::Module, target_def_id.to_def_id())),
                            PendingItemTarget::LocalModule(target),
                        )
                    }
                    Ok(UseTarget::ForeignPackage(_)) => {
                        // The implicit toolchain packages have no source
                        // tree, so no foreign scope ever materializes for
                        // them. Intercept the known synthesized modules of
                        // `sai:core` here: their items resolve through the
                        // synthesized tables rather than package scopes.
                        if parsed.package_identity == "sai:core"
                            && let [segment] = parsed.segments.as_slice()
                            && &*symbols.resolve(*segment)? == "num"
                        {
                            (
                                None,
                                PendingItemTarget::ImplicitCoreModule {
                                    module_name: *segment,
                                },
                            )
                        } else {
                            (None, PendingItemTarget::Deferred)
                        }
                    }
                    Err(UseTargetError::Path(UsePathError::Intern(error))) => {
                        return Err(PackageScopesError::Interner(error));
                    }
                    Err(UseTargetError::Path(_)) => (None, PendingItemTarget::Unavailable),
                    Err(UseTargetError::Module(
                        ModuleTargetError::MissingRootModule
                        | ModuleTargetError::UseOfCurrentModule(_),
                    )) => (None, PendingItemTarget::Unavailable),
                    Err(UseTargetError::Module(ModuleTargetError::UnknownModule { .. })) => {
                        match local_interface_target(module_tree, scopes, &parsed) {
                            Some(def_id) => (
                                Some(Res::Def(DefKind::Interface, def_id)),
                                PendingItemTarget::LocalInterface(def_id),
                            ),
                            None => (None, PendingItemTarget::Unavailable),
                        }
                    }
                    Err(UseTargetError::Module(ModuleTargetError::InvalidModuleTree)) => {
                        return Err(PackageScopesError::InvalidModuleTree);
                    }
                    Err(UseTargetError::Module(ModuleTargetError::InvalidCurrentModule)) => {
                        return Err(PackageScopesError::InvalidCurrentModule);
                    }
                    Err(UseTargetError::Module(ModuleTargetError::Symbol(error))) => {
                        return Err(PackageScopesError::Symbol(error));
                    }
                    Err(UseTargetError::PackageInterner(error)) => {
                        return Err(PackageScopesError::Package(error));
                    }
                    Err(UseTargetError::PackageKeyMismatch { .. }) => {
                        return Err(PackageScopesError::PackageMismatch);
                    }
                    Err(UseTargetError::UnsupportedPackageKey(_)) => {
                        return Err(PackageScopesError::UnsupportedPackageKey);
                    }
                }
            };
            // An omitted Generated interface already has diagnostics owned
            // by its source package. Keep its `Err` binding in this scope so
            // later references do not acquire a second unresolved-name error.
            let retain_error_binding =
                target == PendingItemTarget::Unavailable && target_res == Some(Res::Err);

            if let PendingItemTarget::WitInterface {
                view_index,
                interface,
                ..
            } = target
                && reported_shadowed_interfaces.insert(interface)
            {
                if let Some(view_scope) = foreign_wit_views.get(view_index)
                    && let Some(view_interface) = view_interface_by_def(view_scope.view, interface)
                    && !view_interface.shadowed.is_empty()
                {
                    diagnostics.push(wit_item_shadowed_diagnostic(
                        view_interface,
                        source_location(input, path_range)?,
                        &package_identity,
                        symbols,
                    )?);
                }
            }

            if let Some(binding_name) = binding_name {
                let name = binding_name.symbol();
                let name_spelling = symbols.resolve(name)?;
                let name_range =
                    use_binding_name_range(entry, input, &parsed, path_range, symbols)?;
                let name_span = Span::new(input.filtered.item_tree.file, name_range);
                let location = source_location(input, name_range)?;
                let mut valid_binding = true;

                if binding_name.requires_alias() {
                    let mut diagnostic = use_binding_diagnostic(
                        Code::UseBindingIsKeyword,
                        Severity::Error,
                        format!(
                            "derived use binding `{name_spelling}` is a keyword or reserved word; an alias is required"
                        ),
                        "binding name",
                        location.clone(),
                        &package_identity,
                    );
                    diagnostic
                        .data
                        .insert("name".to_owned(), Value::String(name_spelling.to_string()));
                    diagnostics.push(diagnostic);
                    let module_scopes = scopes
                        .modules
                        .get_mut(raw_module_id)
                        .ok_or(PackageScopesError::MissingModuleInput(module_id))?;
                    push_import_binding(
                        module_scopes,
                        entry,
                        None,
                        name,
                        name_span,
                        Res::Err,
                        false,
                        false,
                        false,
                        false,
                    )?;
                    valid_binding = false;
                } else if is_reserved_type_name(&name_spelling) {
                    diagnostics.push(use_binding_diagnostic(
                        Code::ReservedTypeName,
                        Severity::Error,
                        format!("`{name_spelling}` is a reserved type name"),
                        "reserved name",
                        location.clone(),
                        &package_identity,
                    ));
                    let module_scopes = scopes
                        .modules
                        .get_mut(raw_module_id)
                        .ok_or(PackageScopesError::MissingModuleInput(module_id))?;
                    push_import_binding(
                        module_scopes,
                        entry,
                        None,
                        name,
                        name_span,
                        Res::Err,
                        false,
                        false,
                        false,
                        false,
                    )?;
                    valid_binding = false;
                }

                if valid_binding
                    && (target_res.is_some()
                        || test_only
                        || target == PendingItemTarget::Inactive
                        || matches!(
                            target,
                            PendingItemTarget::UnknownPackage | PendingItemTarget::StageGated
                        ))
                {
                    let module_scopes = scopes
                        .modules
                        .get_mut(raw_module_id)
                        .ok_or(PackageScopesError::MissingModuleInput(module_id))?;
                    push_import_binding(
                        module_scopes,
                        entry,
                        None,
                        name,
                        name_span,
                        target_res.unwrap_or(Res::Err),
                        test_only,
                        test_only
                            && matches!(
                                target,
                                PendingItemTarget::TestOnly | PendingItemTarget::Unavailable
                            ),
                        target == PendingItemTarget::Inactive,
                        matches!(
                            target,
                            PendingItemTarget::UnknownPackage | PendingItemTarget::StageGated
                        ) || retain_error_binding,
                    )?;
                }
            }

            for (raw_item_index, item) in entry.items.iter().enumerate() {
                let item_binding = match derive_use_item_binding(item, symbols) {
                    Ok(binding) => binding,
                    Err(
                        UseItemBindingError::SourceSymbol(error)
                        | UseItemBindingError::AliasSymbol(error),
                    ) => {
                        return Err(PackageScopesError::Symbol(error));
                    }
                    Err(
                        UseItemBindingError::MissingSourceName
                        | UseItemBindingError::MissingAlias
                        | UseItemBindingError::MalformedSourceName
                        | UseItemBindingError::MalformedAlias,
                    ) => continue,
                };
                let item_index = u32::try_from(raw_item_index)
                    .map_err(|_| PackageScopesError::TooManyDefinitions)?;
                let source_span = Span::new(input.filtered.item_tree.file, item.range);
                let binding_range =
                    use_item_binding_name_range(entry, input, raw_item_index, item)?;
                let binding_span = Span::new(input.filtered.item_tree.file, binding_range);
                let module_scopes = scopes
                    .modules
                    .get_mut(raw_module_id)
                    .ok_or(PackageScopesError::MissingModuleInput(module_id))?;
                let import = push_import_binding(
                    module_scopes,
                    entry,
                    Some(item_index),
                    item_binding.binding_name,
                    binding_span,
                    Res::Err,
                    test_only,
                    test_only
                        && matches!(
                            target,
                            PendingItemTarget::TestOnly | PendingItemTarget::Unavailable
                        ),
                    target == PendingItemTarget::Inactive,
                    matches!(
                        target,
                        PendingItemTarget::UnknownPackage | PendingItemTarget::StageGated
                    ) || retain_error_binding,
                )?;
                pending_items.push(PendingLocalUseItem {
                    module: module_id,
                    target,
                    item_index,
                    import,
                    source_name: item_binding.source_name,
                    binding_name: item_binding.binding_name,
                    source_span,
                    binding_span,
                    alias_case_mismatch: item_binding.alias_case_mismatch,
                    is_pub: entry.is_pub,
                    test_only,
                });
            }
        }
    }

    resolve_local_use_items(
        module_inputs,
        scopes,
        pending_items,
        foreign_scopes,
        foreign_wit_views,
        unavailable_wit_identities,
        foreign_source_member_scopes,
        packages,
        symbols,
        &package_identity,
        &mut diagnostics,
    )?;
    insert_resolved_imports_into_scopes(
        module_inputs,
        scopes,
        symbols,
        &package_identity,
        def_paths,
        &mut diagnostics,
    )?;

    Ok(diagnostics)
}

fn use_item_binding_name_range(
    entry: &UseEntry,
    input: &FilteredModule<'_>,
    item_index: usize,
    item: &sai_hir::item_tree::UseItem,
) -> Result<TextRange, PackageScopesError> {
    if item.alias.is_none() {
        return Ok(item.range);
    }
    let file = input.filtered.item_tree.file;
    let syntax = input
        .ast_ids
        .pointer(entry.ast_id)
        .and_then(|pointer| pointer.resolve(file, input.root))
        .ok_or(PackageScopesError::MissingAstNode)?;
    let use_decl = ast::UseDecl::cast(syntax).ok_or(PackageScopesError::NameMismatch)?;
    use_decl
        .items()
        .and_then(|items| items.items().nth(item_index))
        .and_then(|item| item.alias())
        .map(|name| name.syntax().text_range())
        .ok_or(PackageScopesError::MissingName)
}

fn use_package_identity_range(
    package_path_range: TextRange,
    identity: &str,
) -> Result<TextRange, PackageScopesError> {
    let start = package_path_range.start().raw();
    let end = start
        .checked_add(
            u32::try_from(identity.len()).map_err(|_| PackageScopesError::InvalidSourceRange)?,
        )
        .ok_or(PackageScopesError::InvalidSourceRange)?;
    let range = TextRange::new(TextSize::new(start), TextSize::new(end))
        .ok_or(PackageScopesError::InvalidSourceRange)?;
    if range.end() > package_path_range.end() {
        return Err(PackageScopesError::InvalidSourceRange);
    }
    Ok(range)
}

fn resolve_local_use_items(
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    pending: Vec<PendingLocalUseItem>,
    foreign_scopes: &[ForeignPackageScope<'_>],
    foreign_wit_views: &[ForeignWitViewScope<'_>],
    unavailable_wit_identities: &[String],
    foreign_source_member_scopes: &[ForeignSourceMemberScope<'_>],
    packages: &PackageInterner,
    symbols: &Interner,
    package_identity: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), PackageScopesError> {
    let mut pub_use_candidates = HashMap::new();
    for (index, item) in pending.iter().enumerate() {
        if !item.is_pub
            || item.test_only
            || matches!(
                item.target,
                PendingItemTarget::Unavailable
                    | PendingItemTarget::Inactive
                    | PendingItemTarget::UnknownPackage
                    | PendingItemTarget::StageGated
                    | PendingItemTarget::TestOnly
            )
        {
            continue;
        }
        let name = symbols.resolve(item.binding_name)?;
        if is_reserved_type_name(&name) {
            continue;
        }
        pub_use_candidates
            .entry((item.module, item.binding_name))
            .or_insert_with(Vec::new)
            .push(index);
    }

    let requesting_package = scopes
        .modules
        .first()
        .ok_or(PackageScopesError::InvalidModuleTree)?
        .module_def_id
        .package();
    let wit_member_index = ModuleMemberIndex::new_with_wit_views(
        std::iter::empty(),
        foreign_wit_views.iter().map(|scope| scope.view),
        symbols,
    );
    let mut resolver = LocalModuleMemberResolver {
        module_inputs,
        scopes,
        pending: &pending,
        foreign_scopes,
        foreign_wit_views,
        unavailable_wit_identities,
        foreign_source_member_scopes,
        packages,
        wit_member_index,
        requesting_package,
        pub_use_candidates,
        memo: HashMap::new(),
        stack: Vec::new(),
        reported_cycles: std::collections::HashSet::new(),
        reported_unresolved: std::collections::HashSet::new(),
        reported_private_reexports: std::collections::HashSet::new(),
        symbols,
        package_identity,
        diagnostics,
    };

    // Build all public member namespaces before ordinary imports use them.
    // `lookup` still resolves re-export chains recursively, but this pass
    // order makes diagnostics and member-name suggestions observe completed
    // local `X(M)` tables.
    for item in pending.iter().filter(|item| item.is_pub) {
        resolver.resolve_item_import(item)?;
    }
    for item in pending.iter().filter(|item| !item.is_pub) {
        resolver.resolve_item_import(item)?;
    }
    Ok(())
}

fn insert_resolved_imports_into_scopes(
    module_inputs: &BTreeMap<ModuleId, FilteredModule<'_>>,
    scopes: &mut Phase1PackageScopes,
    symbols: &Interner,
    package_identity: &str,
    def_paths: &DefPathInterner,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), PackageScopesError> {
    for (raw_module_id, module_scope) in scopes.modules.iter_mut().enumerate() {
        let module_id = ModuleId::from_raw(
            u32::try_from(raw_module_id).map_err(|_| PackageScopesError::TooManyModules)?,
        );
        let input = module_inputs
            .get(&module_id)
            .ok_or(PackageScopesError::MissingModuleInput(module_id))?;
        let mut events = module_scope
            .declared
            .iter()
            .map(|(name, binding)| {
                Ok((
                    binding.name_span.range.start().raw(),
                    symbols.resolve(*name)?.to_string(),
                    *name,
                    binding.clone(),
                    None,
                ))
            })
            .collect::<Result<Vec<_>, PackageScopesError>>()?;
        for (raw_import_index, import) in module_scope.imports.iter().enumerate() {
            if import.res == Res::Err && !import.inactive && !import.retain_for_conflicts {
                continue;
            }
            let import_index = ImportIndex(
                u32::try_from(raw_import_index)
                    .map_err(|_| PackageScopesError::TooManyDefinitions)?,
            );
            let origin = if import.is_pub && import.item_index.is_some() {
                BindingOrigin::PubUse {
                    import: import_index,
                }
            } else {
                BindingOrigin::Use {
                    import: import_index,
                }
            };
            let visibility = if import.is_pub && import.item_index.is_some() {
                Visibility::Pub
            } else {
                Visibility::Private
            };
            events.push((
                import.name_span.range.start().raw(),
                symbols.resolve(import.name)?.to_string(),
                import.name,
                Binding {
                    res: import.res,
                    name_span: import.name_span,
                    origin,
                    visibility,
                },
                Some(import_index),
            ));
        }
        events.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
                .then_with(|| {
                    left.4
                        .map(|index| index.0)
                        .cmp(&right.4.map(|index| index.0))
                })
        });
        module_scope.scope.clear();
        let mut conflict_scope = HashMap::<Symbol, Binding>::new();
        for (_, spelling, name, binding, import_index) in events {
            let location = source_location(input, binding.name_span.range)?;
            let previous = conflict_scope.get(&name).cloned();
            let current_is_inactive = import_index.is_some_and(|index| {
                module_scope
                    .imports
                    .get(index.0 as usize)
                    .is_some_and(|import| import.inactive)
            });
            let previous_is_inactive = previous.as_ref().is_some_and(|binding| {
                let import = match binding.origin {
                    BindingOrigin::Use { import } | BindingOrigin::PubUse { import } => {
                        module_scope.imports.get(import.0 as usize)
                    }
                    BindingOrigin::Decl => None,
                };
                import.is_some_and(|import| import.inactive)
            });
            let current_is_withheld_public = import_index
                .is_some_and(|index| module_scope.withheld_public_imports.contains(&index));
            match previous {
                None => {
                    let import =
                        import_index.and_then(|index| module_scope.imports.get(index.0 as usize));
                    let is_module_alias = import.is_some_and(|import| import.item_index.is_none());
                    let is_item_import = import.is_some_and(|import| import.item_index.is_some());
                    let is_err_binding = binding.res == Res::Err;
                    let is_prelude_reimport = is_item_import
                        && !is_err_binding
                        && is_shadowable_prelude_name(&spelling)
                        && is_same_prelude_entity(
                            &spelling,
                            binding.res,
                            package_identity,
                            def_paths,
                            symbols,
                        )?;
                    conflict_scope.insert(name, binding.clone());
                    if is_prelude_reimport {
                        diagnostics.push(use_binding_diagnostic(
                            Code::RedundantImport,
                            Severity::Warning,
                            format!("import `{spelling}` already denotes the prelude item"),
                            "redundant import",
                            location.clone(),
                            package_identity,
                        ));
                    } else if !current_is_withheld_public {
                        module_scope.scope.insert(name, binding);
                    }
                    if is_module_alias && !is_err_binding && is_shadowable_prelude_name(&spelling) {
                        diagnostics.push(use_binding_diagnostic(
                            Code::ShadowsPrelude,
                            Severity::Warning,
                            format!("module binding `{spelling}` shadows a prelude binding"),
                            "prelude shadow",
                            location,
                            package_identity,
                        ));
                    } else if is_item_import
                        && !is_err_binding
                        && is_shadowable_prelude_name(&spelling)
                        && !is_prelude_reimport
                    {
                        diagnostics.push(use_binding_diagnostic(
                            Code::ShadowsPrelude,
                            Severity::Warning,
                            format!("module binding `{spelling}` shadows a prelude binding"),
                            "prelude shadow",
                            location,
                            package_identity,
                        ));
                    }
                }
                Some(previous)
                    if previous.res == binding.res
                        && binding.res != Res::Err
                        && !current_is_inactive
                        && !previous_is_inactive =>
                {
                    let redundant_import = import_index
                        .map(|_| (binding.name_span, spelling.clone()))
                        .or_else(|| match previous.origin {
                            BindingOrigin::Use { .. } | BindingOrigin::PubUse { .. } => {
                                Some((previous.name_span, spelling.clone()))
                            }
                            BindingOrigin::Decl => None,
                        });
                    if let Some((span, imported_name)) = redundant_import {
                        diagnostics.push(use_binding_diagnostic(
                            Code::RedundantImport,
                            Severity::Warning,
                            format!("import `{imported_name}` already denotes the same entity"),
                            "redundant import",
                            source_location(input, span.range)?,
                            package_identity,
                        ));
                    }
                }
                Some(previous) => {
                    let previous_is_nonmember_public_import = match previous.origin {
                        BindingOrigin::Use { import } | BindingOrigin::PubUse { import } => {
                            module_scope.withheld_public_imports.contains(&import)
                                || module_scope.imports.get(import.0 as usize).is_some_and(
                                    |previous_import| {
                                        previous_import.is_pub
                                            && previous_import.item_index.is_some()
                                            && (previous_import.test_only
                                                || previous_import.inactive
                                                || matches!(
                                                    previous_import.res,
                                                    Res::Err | Res::TestOnly(_)
                                                ))
                                    },
                                )
                        }
                        BindingOrigin::Decl => false,
                    };
                    if current_is_withheld_public || previous_is_nonmember_public_import {
                        module_scope.deferred_source_members.remove(&name);
                    }
                    if previous_is_nonmember_public_import && !current_is_withheld_public {
                        module_scope.members.remove(&name);
                    }
                    if matches!(binding.origin, BindingOrigin::Decl)
                        && matches!(
                            previous.origin,
                            BindingOrigin::Use { .. } | BindingOrigin::PubUse { .. }
                        )
                        && is_shadowable_prelude_name(&spelling)
                    {
                        scopes.diagnostics.retain(|diagnostic| {
                            diagnostic.code != Code::ShadowsPrelude
                                || diagnostic
                                    .primary()
                                    .is_none_or(|primary| primary.span != binding.name_span)
                        });
                    }
                    let mut diagnostic = use_binding_diagnostic(
                        Code::DuplicateBinding,
                        Severity::Error,
                        format!("`{spelling}` is already bound in this module"),
                        "duplicate binding",
                        location,
                        package_identity,
                    );
                    diagnostic
                        .push_related(Related::DeclaredHere {
                            location: source_location(input, previous.name_span.range)?,
                            what: "earlier binding".to_owned(),
                        })
                        .expect("diagnostics without a source snapshot accept related locations");
                    if let Some(import_index) = import_index {
                        let import = module_scope
                            .imports
                            .get_mut(import_index.0 as usize)
                            .ok_or(PackageScopesError::InvalidModuleTree)?;
                        import.res = Res::Err;
                    }
                    diagnostics.push(diagnostic);
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LocalMemberLookup {
    Missing,
    Deferred,
    /// A validated source binding exists, but it cannot enter the ordinary
    /// dependent-facing member namespace until its generated WIT view exists.
    DeferredSource(Binding),
    Found(Binding),
    /// A dependency-owned error makes this binding unavailable. Keep its
    /// error resolution in scope to prevent a second unresolved-name error.
    FoundSuppressed(Binding),
    Failed,
    Cycle,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LocalMemberMemo {
    InProgress,
    Done(LocalMemberLookup),
}

struct LocalMemberFrame {
    module: ModuleId,
    name: Symbol,
    pub_use_index: usize,
}

struct LocalModuleMemberResolver<'a> {
    module_inputs: &'a BTreeMap<ModuleId, FilteredModule<'a>>,
    scopes: &'a mut Phase1PackageScopes,
    pending: &'a [PendingLocalUseItem],
    foreign_scopes: &'a [ForeignPackageScope<'a>],
    foreign_wit_views: &'a [ForeignWitViewScope<'a>],
    unavailable_wit_identities: &'a [String],
    foreign_source_member_scopes: &'a [ForeignSourceMemberScope<'a>],
    packages: &'a PackageInterner,
    wit_member_index: ModuleMemberIndex<'a>,
    requesting_package: PackageId,
    pub_use_candidates: HashMap<(ModuleId, Symbol), Vec<usize>>,
    memo: HashMap<(ModuleId, Symbol), LocalMemberMemo>,
    stack: Vec<LocalMemberFrame>,
    reported_cycles: std::collections::HashSet<usize>,
    reported_unresolved: std::collections::HashSet<(ModuleId, ImportIndex)>,
    reported_private_reexports: std::collections::HashSet<(ModuleId, ImportIndex)>,
    symbols: &'a Interner,
    package_identity: &'a str,
    diagnostics: &'a mut Vec<Diagnostic>,
}

impl LocalModuleMemberResolver<'_> {
    fn resolve_item_import(
        &mut self,
        item: &PendingLocalUseItem,
    ) -> Result<(), PackageScopesError> {
        if item.alias_case_mismatch {
            let source_name = self.symbols.resolve(item.source_name)?;
            let binding_name = self.symbols.resolve(item.binding_name)?;
            let location = self.location(item.module, item.binding_span)?;
            self.diagnostics.push(use_binding_diagnostic(
                Code::AliasCaseMismatch,
                Severity::Error,
                format!(
                    "item alias `{binding_name}` has a different case class from `{source_name}`"
                ),
                "case mismatch",
                location,
                self.package_identity,
            ));
        }

        let binding_name = self.symbols.resolve(item.binding_name)?;
        if is_reserved_type_name(&binding_name) {
            self.diagnostics.push(use_binding_diagnostic(
                Code::ReservedTypeName,
                Severity::Error,
                format!("`{binding_name}` is a reserved type name"),
                "reserved name",
                self.location(item.module, item.binding_span)?,
                self.package_identity,
            ));
            self.set_import_res(item.module, item.import, Res::Err)?;
            return Ok(());
        }

        if item.is_pub
            && item.test_only
            && matches!(
                item.target,
                PendingItemTarget::ForeignModule { .. } | PendingItemTarget::WitInterface { .. }
            )
        {
            self.set_import_res(item.module, item.import, Res::Err)?;
            self.retain_import_for_conflicts(item.module, item.import)?;
            return Ok(());
        }

        let result = match item.target {
            PendingItemTarget::LocalModule(module) => self.lookup(module, item.source_name)?,
            PendingItemTarget::ForeignModule {
                package_scope_index,
                module,
            } => {
                self.lookup_foreign_module_member(package_scope_index, module, item.source_name)?
            }
            PendingItemTarget::WitInterface {
                view_index,
                interface,
                source_interface,
            } => self.lookup_wit_interface_member(
                view_index,
                interface,
                source_interface,
                item.source_name,
                item.binding_span,
            )?,
            PendingItemTarget::ImplicitCoreModule { module_name } => {
                self.lookup_core_module_member(module_name, item.source_name, item.binding_span)?
            }
            PendingItemTarget::LocalInterface(interface) => {
                self.lookup_interface_member(interface, item.source_name)?
            }
            PendingItemTarget::Deferred => {
                // The dependency is not an active source package scope.
                return Ok(());
            }
            PendingItemTarget::Inactive
            | PendingItemTarget::Unavailable
            | PendingItemTarget::UnknownPackage
            | PendingItemTarget::StageGated
            | PendingItemTarget::TestOnly => {
                // The use-target pass owns missing, current-module, and
                // malformed-target diagnostics. Inactive and test-only
                // targets were classified before member lookup.
                return Ok(());
            }
        };
        let recorded_import = self
            .scopes
            .modules
            .get(item.module.raw() as usize)
            .and_then(|module| module.imports.get(item.import.0 as usize))
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        debug_assert_eq!(recorded_import.item_index, Some(item.item_index));
        debug_assert_eq!(recorded_import.name, item.binding_name);
        if let LocalMemberLookup::DeferredSource(target_binding) = &result {
            let is_foreign_target = matches!(
                item.target,
                PendingItemTarget::ForeignModule { .. } | PendingItemTarget::WitInterface { .. }
            );
            if is_foreign_target && !item.is_pub && target_binding.visibility == Visibility::Private
            {
                self.report_private_item(item)?;
                self.set_import_res(item.module, item.import, Res::Err)?;
                return Ok(());
            }
            if item.is_pub && target_binding.visibility != Visibility::Pub {
                self.report_private_reexport(item)?;
                self.set_import_res(item.module, item.import, Res::Err)?;
                return Ok(());
            }
            if item.is_pub {
                let binding = Binding {
                    res: target_binding.res,
                    name_span: item.binding_span,
                    origin: BindingOrigin::PubUse {
                        import: item.import,
                    },
                    visibility: Visibility::Pub,
                };
                let module_scope = self
                    .scopes
                    .modules
                    .get_mut(item.module.raw() as usize)
                    .ok_or(PackageScopesError::MissingModuleInput(item.module))?;
                module_scope
                    .deferred_source_members
                    .entry(item.binding_name)
                    .or_insert(binding);
                module_scope.withheld_public_imports.insert(item.import);
                self.set_import_res(item.module, item.import, Res::Err)?;
                self.retain_import_for_conflicts(item.module, item.import)?;
            }
            return Ok(());
        }
        let (target_binding, retain_error_binding) = match result {
            LocalMemberLookup::Found(binding) => (binding, false),
            LocalMemberLookup::FoundSuppressed(binding) => (binding, true),
            LocalMemberLookup::Cycle => {
                self.set_import_res(item.module, item.import, Res::Err)?;
                return Ok(());
            }
            LocalMemberLookup::Missing | LocalMemberLookup::Failed => {
                self.report_unresolved_import(item)?;
                self.set_import_res(item.module, item.import, Res::Err)?;
                return Ok(());
            }
            LocalMemberLookup::Deferred => return Ok(()),
            LocalMemberLookup::DeferredSource(_) => {
                return Err(PackageScopesError::InvalidModuleTree);
            }
        };

        let is_foreign_target = matches!(
            item.target,
            PendingItemTarget::ForeignModule { .. } | PendingItemTarget::WitInterface { .. }
        );
        if is_foreign_target && !item.is_pub && target_binding.visibility == Visibility::Private {
            self.report_private_item(item)?;
            self.set_import_res(item.module, item.import, Res::Err)?;
            if retain_error_binding {
                self.retain_import_for_conflicts(item.module, item.import)?;
            }
            return Ok(());
        }

        if item.is_pub && target_binding.visibility != Visibility::Pub {
            self.report_private_reexport(item)?;
            self.set_import_res(item.module, item.import, Res::Err)?;
            if retain_error_binding {
                self.retain_import_for_conflicts(item.module, item.import)?;
            }
            return Ok(());
        }

        let res = target_binding.res;
        self.set_import_res(item.module, item.import, res)?;
        if retain_error_binding {
            self.retain_import_for_conflicts(item.module, item.import)?;
        }
        let visibility = if item.is_pub {
            Visibility::Pub
        } else {
            Visibility::Private
        };
        let origin = if item.is_pub {
            BindingOrigin::PubUse {
                import: item.import,
            }
        } else {
            BindingOrigin::Use {
                import: item.import,
            }
        };
        let binding = Binding {
            res,
            name_span: item.binding_span,
            origin,
            visibility,
        };
        if item.is_pub {
            let module_scope = self
                .scopes
                .modules
                .get_mut(item.module.raw() as usize)
                .ok_or(PackageScopesError::MissingModuleInput(item.module))?;
            // The member namespace is computed independently from ordinary
            // scope conflicts. A colliding module alias still cannot hide a
            // successful public re-export from another module.
            module_scope
                .members
                .entry(item.binding_name)
                .or_insert_with(|| binding.clone());
        }
        Ok(())
    }

    fn lookup_interface_member(
        &self,
        interface: DefId,
        name: Symbol,
    ) -> Result<LocalMemberLookup, PackageScopesError> {
        let scope = self
            .scopes
            .interfaces
            .get(&interface)
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        Ok(scope
            .members
            .get(&name)
            .cloned()
            .map(LocalMemberLookup::Found)
            .unwrap_or(LocalMemberLookup::Missing))
    }

    /// Resolve an item of a synthesized implicit `sai:core` module.
    ///
    /// The implicit toolchain packages have no source tree, so member
    /// lookup reads the synthesized item tables instead of package
    /// scopes. Only `num` with its integer constants (spec 16.8.1)
    /// exists so far; the binding's span is the importing use site
    /// because there is no declaration source to point at.
    fn lookup_core_module_member(
        &self,
        module_name: Symbol,
        name: Symbol,
        name_span: Span,
    ) -> Result<LocalMemberLookup, PackageScopesError> {
        if &*self.symbols.resolve(module_name)? != "num" {
            return Ok(LocalMemberLookup::Missing);
        }
        let item = self.symbols.resolve(name)?;
        let Some((_, index, _)) = crate::prelude::CORE_NUM_INTEGER_CONSTANTS
            .iter()
            .chain(crate::prelude::CORE_NUM_FLOAT_CONSTANTS.iter())
            .find(|(constant, _, _)| *constant == &*item)
        else {
            return Ok(LocalMemberLookup::Missing);
        };
        let package = self
            .packages
            .intern("sai:core")
            .map_err(PackageScopesError::Package)?;
        let def = sai_hir::DefId::from_foreign(
            package,
            <sai_hir::DefIndex as sai_intern::Idx>::from_raw(*index),
        );
        Ok(LocalMemberLookup::Found(Binding {
            res: Res::Def(DefKind::Const, def),
            name_span,
            origin: BindingOrigin::Decl,
            visibility: Visibility::Pub,
        }))
    }

    fn lookup_foreign_module_member(
        &self,
        package_scope_index: usize,
        module: ModuleId,
        name: Symbol,
    ) -> Result<LocalMemberLookup, PackageScopesError> {
        let foreign = self
            .foreign_scopes
            .get(package_scope_index)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let module_scope = foreign
            .scopes
            .modules
            .get(module.raw() as usize)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let Some(mut binding) = module_scope
            .members
            .get(&name)
            .or_else(|| module_scope.deferred_source_members.get(&name))
            .cloned()
        else {
            return Ok(LocalMemberLookup::Missing);
        };
        let Res::Def(DefKind::Interface, source_interface) = binding.res else {
            return Ok(LocalMemberLookup::Found(binding));
        };
        let Some((_, view_scope)) = generated_view_for_source_interface(
            self.foreign_wit_views,
            foreign.visible_identity,
            source_interface,
        ) else {
            let wit_resolution_is_active =
                !self.foreign_wit_views.is_empty() || !self.unavailable_wit_identities.is_empty();
            if (source_interface.package != foreign.module_tree.package && wit_resolution_is_active)
                || self
                    .unavailable_wit_identities
                    .iter()
                    .any(|identity| identity == foreign.visible_identity)
            {
                return Ok(LocalMemberLookup::DeferredSource(binding));
            }
            return Ok(LocalMemberLookup::Found(binding));
        };
        let has_origins = view_scope
            .view
            .interfaces
            .values()
            .any(|interface| interface.origin_identity.is_some());
        if !has_origins {
            if !view_scope.view.complete {
                return Ok(LocalMemberLookup::DeferredSource(binding));
            }
            // A Generated view without origins has no source interface
            // replacement. The source package owns the interface diagnostics.
            binding.res = Res::Err;
            return Ok(LocalMemberLookup::FoundSuppressed(binding));
        }
        let origin =
            generated_origin_identity(source_interface, view_scope, self.packages, self.symbols)?;
        let Some(view_interface) = view_scope
            .view
            .interfaces
            .values()
            .find(|interface| interface.origin_identity.as_ref() == Some(&origin))
        else {
            if !view_scope.view.complete {
                return Ok(LocalMemberLookup::DeferredSource(binding));
            }
            binding.res = Res::Err;
            return Ok(LocalMemberLookup::FoundSuppressed(binding));
        };
        binding.res = Res::Def(DefKind::Interface, view_interface.def);
        Ok(LocalMemberLookup::Found(binding))
    }

    fn lookup_wit_interface_member(
        &self,
        view_index: usize,
        interface: DefId,
        source_interface: Option<DefId>,
        name: Symbol,
        import_span: Span,
    ) -> Result<LocalMemberLookup, PackageScopesError> {
        let scope = self
            .foreign_wit_views
            .get(view_index)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let view_interface = view_interface_by_def(scope.view, interface)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        if source_interface.is_some() && view_interface.origin_identity.is_none() {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
        let target = ModuleTarget::from_res(Res::Def(DefKind::Interface, interface))
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        match self
            .wit_member_index
            .lookup_target(target, name, self.requesting_package)
        {
            ModuleMemberLookup::WitMember(res) => Ok(LocalMemberLookup::Found(Binding {
                res,
                // WIT declarations do not have source spans. This temporary
                // binding is only carried through the import/re-export
                // algorithm and points at the user's import site.
                name_span: import_span,
                origin: BindingOrigin::Decl,
                visibility: Visibility::Pub,
            })),
            ModuleMemberLookup::DeferredWit => {
                if let Some(source_interface) = source_interface {
                    self.lookup_omitted_generated_member(scope, source_interface, name, import_span)
                } else {
                    Ok(LocalMemberLookup::Deferred)
                }
            }
            ModuleMemberLookup::Missing => {
                if let Some(source_interface) = source_interface {
                    self.lookup_omitted_generated_member(scope, source_interface, name, import_span)
                } else {
                    Ok(LocalMemberLookup::Missing)
                }
            }
            ModuleMemberLookup::NotModule => Ok(LocalMemberLookup::Missing),
            ModuleMemberLookup::Found(_)
            | ModuleMemberLookup::DeferredSource
            | ModuleMemberLookup::InaccessibleDeferred(_)
            | ModuleMemberLookup::Inaccessible(_) => {
                Err(PackageScopesError::ForeignPackageScopeMismatch)
            }
        }
    }

    fn lookup_omitted_generated_member(
        &self,
        view_scope: &ForeignWitViewScope<'_>,
        source_interface: DefId,
        name: Symbol,
        import_span: Span,
    ) -> Result<LocalMemberLookup, PackageScopesError> {
        let source_def_paths = view_scope
            .source_def_paths
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        if !matches!(view_scope.view.unit.kind(), WitUnitKind::Generated { .. })
            || source_def_paths.package() != source_interface.package
        {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
        let source_package_scopes = self
            .foreign_scopes
            .iter()
            .find(|foreign| foreign.module_tree.package == source_interface.package)
            .map(|foreign| foreign.scopes)
            .or_else(|| {
                self.foreign_source_member_scopes
                    .iter()
                    .find(|source| source.module_tree.package == source_interface.package)
                    .map(|source| source.scopes)
            });
        let Some(source_package_scopes) = source_package_scopes else {
            // A transitive source scope is not needed to resolve present WIT
            // members. Without it, defer rather than inventing a missing
            // source item or reporting an unresolved-name cascade.
            return Ok(LocalMemberLookup::Deferred);
        };
        let source_scope = source_package_scopes
            .interfaces
            .get(&source_interface)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let Some(source_member) = source_scope.members.get(&name) else {
            return Ok(LocalMemberLookup::Missing);
        };
        Ok(LocalMemberLookup::FoundSuppressed(Binding {
            res: Res::Err,
            // The omitted source member is known only by its name here; its
            // source span belongs to the dependency, so use the consumer
            // import location for the temporary re-export binding.
            name_span: import_span,
            origin: BindingOrigin::Decl,
            visibility: source_member.visibility,
        }))
    }

    fn lookup(
        &mut self,
        module: ModuleId,
        name: Symbol,
    ) -> Result<LocalMemberLookup, PackageScopesError> {
        let key = (module, name);
        if let Some(module_scope) = self.scopes.modules.get(module.raw() as usize) {
            if let Some(binding) = module_scope.declared.get(&name) {
                return Ok(LocalMemberLookup::Found(binding.clone()));
            }
        } else {
            return Err(PackageScopesError::MissingModuleInput(module));
        }
        match self.memo.get(&key) {
            Some(LocalMemberMemo::Done(result)) => return Ok(result.clone()),
            Some(LocalMemberMemo::InProgress) => {
                self.report_reexport_cycle(module, name)?;
                return Ok(LocalMemberLookup::Cycle);
            }
            None => {}
        }
        let Some(pub_use_indices) = self.pub_use_candidates.get(&key).cloned() else {
            self.memo
                .insert(key, LocalMemberMemo::Done(LocalMemberLookup::Missing));
            return Ok(LocalMemberLookup::Missing);
        };
        self.memo.insert(key, LocalMemberMemo::InProgress);
        let mut saw_deferred = false;
        let mut saw_cycle = false;
        let mut saw_failed = false;
        for pub_use_index in pub_use_indices {
            let edge = self
                .pending
                .get(pub_use_index)
                .ok_or(PackageScopesError::InvalidModuleTree)?
                .clone();
            let target = match edge.target {
                PendingItemTarget::LocalModule(target_module) => {
                    self.stack.push(LocalMemberFrame {
                        module,
                        name,
                        pub_use_index,
                    });
                    let target = self.lookup(target_module, edge.source_name)?;
                    self.stack.pop();
                    target
                }
                PendingItemTarget::ForeignModule {
                    package_scope_index,
                    module,
                } => self.lookup_foreign_module_member(
                    package_scope_index,
                    module,
                    edge.source_name,
                )?,
                PendingItemTarget::ImplicitCoreModule { module_name } => self
                    .lookup_core_module_member(module_name, edge.source_name, edge.binding_span)?,
                PendingItemTarget::WitInterface {
                    view_index,
                    interface,
                    source_interface,
                } => self.lookup_wit_interface_member(
                    view_index,
                    interface,
                    source_interface,
                    edge.source_name,
                    edge.binding_span,
                )?,
                PendingItemTarget::LocalInterface(interface) => {
                    self.lookup_interface_member(interface, edge.source_name)?
                }
                PendingItemTarget::Deferred => {
                    saw_deferred = true;
                    continue;
                }
                PendingItemTarget::Inactive
                | PendingItemTarget::Unavailable
                | PendingItemTarget::UnknownPackage
                | PendingItemTarget::StageGated
                | PendingItemTarget::TestOnly => continue,
            };
            match target {
                LocalMemberLookup::DeferredSource(binding)
                    if binding.visibility == Visibility::Pub =>
                {
                    let result = LocalMemberLookup::DeferredSource(Binding {
                        res: binding.res,
                        name_span: edge.binding_span,
                        origin: BindingOrigin::PubUse {
                            import: edge.import,
                        },
                        visibility: Visibility::Pub,
                    });
                    self.memo.insert(key, LocalMemberMemo::Done(result.clone()));
                    return Ok(result);
                }
                LocalMemberLookup::DeferredSource(_) => {
                    self.report_private_reexport(&edge)?;
                    self.set_import_res(edge.module, edge.import, Res::Err)?;
                    saw_failed = true;
                }
                LocalMemberLookup::Found(binding) if binding.visibility == Visibility::Pub => {
                    self.set_import_res(edge.module, edge.import, binding.res)?;
                    let result = LocalMemberLookup::Found(Binding {
                        res: binding.res,
                        name_span: edge.binding_span,
                        origin: BindingOrigin::PubUse {
                            import: edge.import,
                        },
                        visibility: Visibility::Pub,
                    });
                    self.memo.insert(key, LocalMemberMemo::Done(result.clone()));
                    return Ok(result);
                }
                LocalMemberLookup::FoundSuppressed(binding)
                    if binding.visibility == Visibility::Pub =>
                {
                    self.set_import_res(edge.module, edge.import, Res::Err)?;
                    self.retain_import_for_conflicts(edge.module, edge.import)?;
                    let result = LocalMemberLookup::FoundSuppressed(Binding {
                        res: Res::Err,
                        name_span: edge.binding_span,
                        origin: BindingOrigin::PubUse {
                            import: edge.import,
                        },
                        visibility: Visibility::Pub,
                    });
                    self.memo.insert(key, LocalMemberMemo::Done(result.clone()));
                    return Ok(result);
                }
                LocalMemberLookup::Found(_) => {
                    self.report_private_reexport(&edge)?;
                    self.set_import_res(edge.module, edge.import, Res::Err)?;
                    saw_failed = true;
                }
                LocalMemberLookup::FoundSuppressed(binding) => {
                    self.report_private_reexport(&edge)?;
                    self.set_import_res(edge.module, edge.import, Res::Err)?;
                    self.retain_import_for_conflicts(edge.module, edge.import)?;
                    let result = LocalMemberLookup::FoundSuppressed(Binding {
                        res: Res::Err,
                        name_span: edge.binding_span,
                        origin: BindingOrigin::PubUse {
                            import: edge.import,
                        },
                        visibility: binding.visibility,
                    });
                    self.memo.insert(key, LocalMemberMemo::Done(result.clone()));
                    return Ok(result);
                }
                LocalMemberLookup::Missing | LocalMemberLookup::Failed => {
                    self.report_unresolved_import(&edge)?;
                    self.set_import_res(edge.module, edge.import, Res::Err)?;
                    saw_failed = true;
                }
                LocalMemberLookup::Cycle => {
                    self.set_import_res(edge.module, edge.import, Res::Err)?;
                    saw_cycle = true;
                }
                LocalMemberLookup::Deferred => {
                    saw_deferred = true;
                }
            }
        }
        let result = if saw_deferred {
            LocalMemberLookup::Deferred
        } else if saw_cycle {
            LocalMemberLookup::Cycle
        } else if saw_failed {
            LocalMemberLookup::Failed
        } else {
            LocalMemberLookup::Missing
        };
        self.memo.insert(key, LocalMemberMemo::Done(result.clone()));
        Ok(result)
    }

    fn report_reexport_cycle(
        &mut self,
        module: ModuleId,
        name: Symbol,
    ) -> Result<(), PackageScopesError> {
        let cycle_start = self
            .stack
            .iter()
            .position(|frame| frame.module == module && frame.name == name)
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        let mut cycle_edges = self.stack[cycle_start..]
            .iter()
            .map(|frame| frame.pub_use_index)
            .collect::<Vec<_>>();
        cycle_edges.sort_unstable();
        cycle_edges.dedup();
        for index in &cycle_edges {
            let item = self
                .pending
                .get(*index)
                .ok_or(PackageScopesError::InvalidModuleTree)?;
            self.set_import_res(item.module, item.import, Res::Err)?;
        }
        if cycle_edges
            .iter()
            .all(|index| self.reported_cycles.contains(index))
        {
            return Ok(());
        }

        let mut cycle_items = cycle_edges
            .iter()
            .filter_map(|index| self.pending.get(*index).map(|item| (item, *index)))
            .collect::<Vec<_>>();
        cycle_items.sort_by(|(left, _), (right, _)| {
            let left_path = self
                .module_inputs
                .get(&left.module)
                .map(|input| input.source_ref.path.as_bytes())
                .unwrap_or_default();
            let right_path = self
                .module_inputs
                .get(&right.module)
                .map(|input| input.source_ref.path.as_bytes())
                .unwrap_or_default();
            left_path.cmp(right_path).then_with(|| {
                left.binding_span
                    .range
                    .start()
                    .cmp(&right.binding_span.range.start())
            })
        });
        let Some((primary_item, primary_import)) = cycle_items.first().copied() else {
            return Err(PackageScopesError::InvalidModuleTree);
        };
        let name = self.symbols.resolve(primary_item.binding_name)?;
        let mut diagnostic = use_binding_diagnostic(
            Code::ReexportCycle,
            Severity::Error,
            format!("re-export cycle involving `{name}`"),
            "re-export cycle",
            self.location(primary_item.module, primary_item.binding_span)?,
            self.package_identity,
        );
        for (item, edge_index) in cycle_items.iter().copied().skip(1) {
            diagnostic
                .push_related(Related::DeclaredHere {
                    location: self.location(item.module, item.binding_span)?,
                    what: "another re-export in this cycle".to_owned(),
                })
                .expect("diagnostics without a source snapshot accept related locations");
            self.reported_cycles.insert(edge_index);
        }
        self.reported_cycles.insert(primary_import);
        self.diagnostics.push(diagnostic);
        Ok(())
    }

    fn report_unresolved_import(
        &mut self,
        item: &PendingLocalUseItem,
    ) -> Result<(), PackageScopesError> {
        if !self.reported_unresolved.insert((item.module, item.import)) {
            return Ok(());
        }
        let name = self.symbols.resolve(item.source_name)?;
        let candidates = match item.target {
            PendingItemTarget::LocalModule(module) => self.suggested_member_names(module, &name)?,
            PendingItemTarget::ForeignModule {
                package_scope_index,
                module,
            } => self.suggested_foreign_member_names(package_scope_index, module, &name)?,
            PendingItemTarget::LocalInterface(interface) => {
                self.suggested_interface_member_names(interface, &name)?
            }
            PendingItemTarget::WitInterface {
                view_index,
                interface,
                ..
            } => self.suggested_wit_interface_member_names(view_index, interface, &name)?,
            PendingItemTarget::ImplicitCoreModule { .. }
            | PendingItemTarget::Deferred
            | PendingItemTarget::Inactive
            | PendingItemTarget::Unavailable
            | PendingItemTarget::UnknownPackage
            | PendingItemTarget::StageGated
            | PendingItemTarget::TestOnly => Vec::new(),
        };
        let mut diagnostic = use_binding_diagnostic(
            Code::UnresolvedImport,
            Severity::Error,
            format!("unresolved import `{name}`"),
            "unresolved import",
            self.location(item.module, item.source_span)?,
            self.package_identity,
        );
        diagnostic
            .data
            .insert("name".to_owned(), Value::String(name.to_string()));
        diagnostic.data.insert(
            "candidates".to_owned(),
            Value::Array(candidates.iter().cloned().map(Value::String).collect()),
        );
        if !candidates.is_empty() {
            diagnostic
                .push_child(Child {
                    kind: ChildKind::Help,
                    message: format!(
                        "similar names: {}",
                        candidates
                            .iter()
                            .map(|candidate| format!("`{candidate}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    location: None,
                })
                .expect("diagnostics without a source snapshot accept help children");
        }
        self.diagnostics.push(diagnostic);
        Ok(())
    }

    fn suggested_member_names(
        &mut self,
        module: ModuleId,
        name: &str,
    ) -> Result<Vec<String>, PackageScopesError> {
        let module_scope = self
            .scopes
            .modules
            .get(module.raw() as usize)
            .ok_or(PackageScopesError::MissingModuleInput(module))?;
        let candidate_symbols = module_scope
            .members
            .keys()
            .copied()
            .chain(
                self.pub_use_candidates
                    .keys()
                    .filter_map(|(candidate_module, symbol)| {
                        (*candidate_module == module).then_some(*symbol)
                    }),
            )
            .collect::<Vec<_>>();
        let mut candidate_symbols = candidate_symbols
            .into_iter()
            .map(|symbol| Ok((self.symbols.resolve(symbol)?.to_string(), symbol)))
            .collect::<Result<Vec<_>, PackageScopesError>>()?;
        candidate_symbols.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
        candidate_symbols.dedup();
        let mut names = Vec::<(u32, Symbol, String)>::new();
        for (spelling, symbol) in candidate_symbols {
            let LocalMemberLookup::Found(binding) = self.lookup(module, symbol)? else {
                continue;
            };
            if is_reserved_type_name(&spelling) {
                continue;
            }
            names.push((binding.name_span.range.start().raw(), symbol, spelling));
        }
        names.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.2.as_bytes().cmp(right.2.as_bytes()))
        });
        let mut seen = std::collections::HashSet::new();
        let mut ranked = names
            .into_iter()
            .filter_map(|(source_order, symbol, spelling)| {
                seen.insert(symbol)
                    .then(|| (damerau_levenshtein(name, &spelling), source_order, spelling))
            })
            .filter(|(distance, _, _)| *distance <= 2)
            .collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.as_bytes().cmp(right.2.as_bytes()))
        });
        Ok(ranked
            .into_iter()
            .take(3)
            .map(|(_, _, spelling)| spelling)
            .collect())
    }

    fn suggested_foreign_member_names(
        &self,
        package_scope_index: usize,
        module: ModuleId,
        name: &str,
    ) -> Result<Vec<String>, PackageScopesError> {
        let foreign = self
            .foreign_scopes
            .get(package_scope_index)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let module_scope = foreign
            .scopes
            .modules
            .get(module.raw() as usize)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let mut candidates = module_scope
            .members
            .keys()
            .copied()
            .map(|symbol| {
                self.symbols
                    .resolve(symbol)
                    .map(|spelling| (spelling.to_string(), symbol))
                    .map_err(PackageScopesError::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        candidates.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
        candidates.dedup_by_key(|(_, symbol)| *symbol);
        let mut ranked = candidates
            .into_iter()
            .filter(|(spelling, _)| !is_reserved_type_name(spelling))
            .map(|(spelling, _)| (damerau_levenshtein(name, &spelling), spelling))
            .filter(|(distance, _)| *distance <= 2)
            .collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
        });
        Ok(ranked
            .into_iter()
            .take(3)
            .map(|(_, spelling)| spelling)
            .collect())
    }

    fn suggested_wit_interface_member_names(
        &self,
        view_index: usize,
        interface: DefId,
        name: &str,
    ) -> Result<Vec<String>, PackageScopesError> {
        let scope = self
            .foreign_wit_views
            .get(view_index)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let interface = view_interface_by_def(scope.view, interface)
            .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
        let mut ranked = interface
            .members
            .keys()
            .filter(|spelling| !is_reserved_type_name(spelling))
            .map(|spelling| (damerau_levenshtein(name, spelling), spelling.clone()))
            .filter(|(distance, _)| *distance <= 2)
            .collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
        });
        Ok(ranked
            .into_iter()
            .take(3)
            .map(|(_, spelling)| spelling)
            .collect())
    }

    fn suggested_interface_member_names(
        &self,
        interface: DefId,
        name: &str,
    ) -> Result<Vec<String>, PackageScopesError> {
        let scope = self
            .scopes
            .interfaces
            .get(&interface)
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        let mut names = scope
            .members
            .iter()
            .map(|(symbol, binding)| {
                Ok((
                    binding.name_span.range.start().raw(),
                    *symbol,
                    self.symbols.resolve(*symbol)?.to_string(),
                ))
            })
            .collect::<Result<Vec<_>, PackageScopesError>>()?;
        names.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.2.as_bytes().cmp(right.2.as_bytes()))
        });
        let mut seen = std::collections::HashSet::new();
        let mut ranked = names
            .into_iter()
            .filter_map(|(source_order, symbol, spelling)| {
                if is_reserved_type_name(&spelling) || !seen.insert(symbol) {
                    None
                } else {
                    Some((damerau_levenshtein(name, &spelling), source_order, spelling))
                }
            })
            .filter(|(distance, _, _)| *distance <= 2)
            .collect::<Vec<_>>();
        ranked.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.as_bytes().cmp(right.2.as_bytes()))
        });
        Ok(ranked
            .into_iter()
            .take(3)
            .map(|(_, _, spelling)| spelling)
            .collect())
    }

    fn report_private_reexport(
        &mut self,
        item: &PendingLocalUseItem,
    ) -> Result<(), PackageScopesError> {
        if !self
            .reported_private_reexports
            .insert((item.module, item.import))
        {
            return Ok(());
        }
        let name = self.symbols.resolve(item.source_name)?;
        self.diagnostics.push(use_binding_diagnostic(
            Code::PrivateReexport,
            Severity::Error,
            format!("cannot re-export non-public item `{name}`"),
            "private item",
            self.location(item.module, item.source_span)?,
            self.package_identity,
        ));
        Ok(())
    }

    fn report_private_item(
        &mut self,
        item: &PendingLocalUseItem,
    ) -> Result<(), PackageScopesError> {
        let name = self.symbols.resolve(item.source_name)?;
        self.diagnostics.push(use_binding_diagnostic(
            Code::PrivateItem,
            Severity::Error,
            format!("cannot import non-public item `{name}` from another package"),
            "private item",
            self.location(item.module, item.source_span)?,
            self.package_identity,
        ));
        Ok(())
    }

    fn set_import_res(
        &mut self,
        module: ModuleId,
        import: ImportIndex,
        res: Res,
    ) -> Result<(), PackageScopesError> {
        let module_scope = self
            .scopes
            .modules
            .get_mut(module.raw() as usize)
            .ok_or(PackageScopesError::MissingModuleInput(module))?;
        let binding = module_scope
            .imports
            .get_mut(import.0 as usize)
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        binding.res = res;
        Ok(())
    }

    fn retain_import_for_conflicts(
        &mut self,
        module: ModuleId,
        import: ImportIndex,
    ) -> Result<(), PackageScopesError> {
        let module_scope = self
            .scopes
            .modules
            .get_mut(module.raw() as usize)
            .ok_or(PackageScopesError::MissingModuleInput(module))?;
        let binding = module_scope
            .imports
            .get_mut(import.0 as usize)
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        binding.retain_for_conflicts = true;
        Ok(())
    }

    fn location(&self, module: ModuleId, span: Span) -> Result<Location, PackageScopesError> {
        let input = self
            .module_inputs
            .get(&module)
            .ok_or(PackageScopesError::MissingModuleInput(module))?;
        source_location(input, span.range)
    }
}

fn damerau_levenshtein(left: &str, right: &str) -> usize {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    let maximum = left.len() + right.len();
    let mut distances = vec![vec![0usize; right.len() + 2]; left.len() + 2];
    distances[0][0] = maximum;
    for index in 0..=left.len() {
        distances[index + 1][0] = maximum;
        distances[index + 1][1] = index;
    }
    for index in 0..=right.len() {
        distances[0][index + 1] = maximum;
        distances[1][index + 1] = index;
    }

    let mut last_seen = HashMap::<char, usize>::new();
    for left_index in 1..=left.len() {
        let mut last_match = 0usize;
        for right_index in 1..=right.len() {
            let previous_left = last_seen.get(&right[right_index - 1]).copied().unwrap_or(0);
            let previous_right = last_match;
            let substitution_cost = if left[left_index - 1] == right[right_index - 1] {
                last_match = right_index;
                0
            } else {
                1
            };
            distances[left_index + 1][right_index + 1] = [
                distances[left_index][right_index] + substitution_cost,
                distances[left_index + 1][right_index] + 1,
                distances[left_index][right_index + 1] + 1,
                distances[previous_left][previous_right]
                    + (left_index - previous_left - 1)
                    + 1
                    + (right_index - previous_right - 1),
            ]
            .into_iter()
            .min()
            .unwrap_or(maximum);
        }
        last_seen.insert(left[left_index - 1], left_index);
    }
    distances[left.len() + 1][right.len() + 1]
}

fn local_interface_target(
    module_tree: &ModuleTree,
    scopes: &Phase1PackageScopes,
    path: &ParsedUsePath,
) -> Option<DefId> {
    let interface_name = path.segments.last().copied()?;
    let parent_path = &path.segments[..path.segments.len() - 1];
    let parent_index = module_tree
        .modules
        .iter()
        .position(|module| module.path.as_slice() == parent_path)?;
    let binding = scopes
        .modules
        .get(parent_index)?
        .declared
        .get(&interface_name)?;
    match binding.res {
        Res::Def(DefKind::Interface, def_id) => Some(def_id),
        Res::Def(_, _) | Res::Local(_) | Res::PrimTy(_) | Res::Err | Res::TestOnly(_) => None,
    }
}

fn foreign_interface(
    foreign: &ForeignPackageScope<'_>,
    path: &ParsedUsePath,
) -> Option<(Visibility, DefId)> {
    let interface_name = path.segments.last().copied()?;
    let parent_path = &path.segments[..path.segments.len() - 1];
    let module_index = foreign
        .module_tree
        .modules
        .iter()
        .position(|module| module.path.as_slice() == parent_path)?;
    let module_scope = foreign.scopes.modules.get(module_index)?;
    let binding = module_scope
        .members
        .get(&interface_name)
        .or_else(|| module_scope.declared.get(&interface_name))?;
    match binding.res {
        Res::Def(DefKind::Interface, def_id) => Some((binding.visibility, def_id)),
        Res::Def(_, _) | Res::Local(_) | Res::PrimTy(_) | Res::Err | Res::TestOnly(_) => None,
    }
}

fn generated_view_for_source_interface<'view, 'data>(
    foreign_wit_views: &'view [ForeignWitViewScope<'data>],
    fallback_visible_identity: &str,
    source_interface: DefId,
) -> Option<(usize, &'view ForeignWitViewScope<'data>)> {
    foreign_wit_views
        .iter()
        .enumerate()
        .find(|(_, scope)| match scope.view.unit.kind() {
            WitUnitKind::Generated { package } => match scope.source_def_paths {
                Some(source_def_paths) => source_def_paths.package() == source_interface.package,
                None => {
                    package == source_interface.package
                        || (scope.directly_visible
                            && scope.visible_identity == fallback_visible_identity)
                }
            },
            WitUnitKind::Dir { .. } | WitUnitKind::Wasi { .. } => false,
        })
}

fn foreign_interface_by_generated_wit_path(
    foreign: &ForeignPackageScope<'_>,
    path: &ParsedUsePath,
    view_scope: &ForeignWitViewScope<'_>,
    packages: &PackageInterner,
    symbols: &Interner,
) -> Result<Option<(Visibility, DefId)>, PackageScopesError> {
    let Some(interface_name) = path.segments.last().copied() else {
        return Ok(None);
    };
    let requested_name = canonical_wit_path_name(&symbols.resolve(interface_name)?);
    let Some(view_interface) = view_interface_by_wit_path_name(view_scope.view, &requested_name)
    else {
        return Ok(None);
    };
    let Some(expected_origin) = view_interface.origin_identity.as_ref() else {
        return Ok(None);
    };
    let parent_path = &path.segments[..path.segments.len() - 1];
    let Some(module_index) = foreign
        .module_tree
        .modules
        .iter()
        .position(|module| module.path.as_slice() == parent_path)
    else {
        return Ok(None);
    };
    let module_scope = foreign
        .scopes
        .modules
        .get(module_index)
        .ok_or(PackageScopesError::ForeignPackageScopeMismatch)?;
    for binding in module_scope
        .members
        .values()
        .chain(module_scope.declared.values())
    {
        let Res::Def(DefKind::Interface, source_interface) = binding.res else {
            continue;
        };
        if view_scope
            .source_def_paths
            .is_none_or(|source_def_paths| source_def_paths.package() != source_interface.package)
        {
            // A re-export may point to a transitive owner's source package.
            // Do not ask this view's source interner to canonicalize it.
            continue;
        }
        if &generated_origin_identity(source_interface, view_scope, packages, symbols)?
            == expected_origin
        {
            return Ok(Some((binding.visibility, source_interface)));
        }
    }
    Ok(None)
}

fn view_interface_by_wit_path_name<'a>(
    view: &'a WitView,
    canonical_name: &str,
) -> Option<&'a ViewInterface> {
    view.interfaces.values().find(|interface| {
        canonical_wit_path_name(&view.model.interfaces[interface.wit].name) == canonical_name
    })
}

fn view_has_wit_path_world(view: &WitView, canonical_name: &str) -> bool {
    view.worlds
        .values()
        .any(|world| canonical_wit_path_name(&view.model.worlds[world.wit].name) == canonical_name)
}

fn view_interface_by_def(view: &WitView, def: DefId) -> Option<&ViewInterface> {
    view.interfaces
        .values()
        .find(|interface| interface.def == def)
}

/// WIT package path segments use lowercase kebab-case, while the WIT model
/// retains all-uppercase words in their original spelling.
fn canonical_wit_path_name(name: &str) -> String {
    name.split('-')
        .map(|word| {
            if word.bytes().any(|byte| byte.is_ascii_alphabetic())
                && word
                    .bytes()
                    .filter(u8::is_ascii_alphabetic)
                    .all(|byte| byte.is_ascii_uppercase())
            {
                word.to_ascii_lowercase()
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

fn rank_unknown_wit_item_candidates(
    name: &str,
    candidates: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let candidates = candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.clone()))
        .collect::<Vec<_>>();
    let include_all = candidates.len() <= 5;
    let maximum_distance = (name.chars().count() / 3).max(1);
    let mut ranked = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(declaration_order, candidate)| {
            let distance = damerau_levenshtein(name, &candidate);
            (include_all || distance <= maximum_distance).then_some((
                distance,
                declaration_order,
                candidate,
            ))
        })
        .collect::<Vec<_>>();
    ranked.sort_by_key(|(distance, declaration_order, _)| (*distance, *declaration_order));
    ranked
        .into_iter()
        .take(10)
        .map(|(_, _, candidate)| candidate)
        .collect()
}

fn generated_origin_identity(
    source_def: DefId,
    scope: &ForeignWitViewScope<'_>,
    packages: &PackageInterner,
    symbols: &Interner,
) -> Result<WitViewOriginIdentity, PackageScopesError> {
    let Some(source_def_paths) = scope.source_def_paths else {
        return Err(PackageScopesError::ForeignPackageScopeMismatch);
    };
    let path = match source_def_paths.resolve_def_id(source_def) {
        Ok(Some(path)) => path,
        Ok(None)
        | Err(DefPathInternerError::ForeignDefinitionId | DefPathInternerError::WrongPackage) => {
            return Err(PackageScopesError::ForeignPackageScopeMismatch);
        }
        Err(error) => return Err(PackageScopesError::DefPath(error)),
    };
    if !matches!(
        path.data().last().map(|component| &component.data),
        Some(DefPathData::Interface(_))
    ) {
        return Err(PackageScopesError::ForeignPackageScopeMismatch);
    }
    let canonical_path = canonical_source_interface_path(path.data(), symbols)?;
    let path_hash = DefPathHash::compute(&path, packages, symbols)
        .map_err(PackageScopesError::DefPathValidation)?;
    Ok(WitViewOriginIdentity {
        path_hash,
        canonical_path,
    })
}

fn canonical_source_interface_path(
    components: &[DisambiguatedDefPathData],
    symbols: &Interner,
) -> Result<String, PackageScopesError> {
    let mut output = String::new();
    for component in components {
        let (tag, symbol) = match component.data {
            DefPathData::Module(name) => ("module", name),
            DefPathData::Interface(name) => ("interface", name),
            _ => return Err(PackageScopesError::ForeignPackageScopeMismatch),
        };
        let spelling = symbols.resolve(symbol)?;
        output.push_str(tag);
        output.push('[');
        output.push_str(&spelling.len().to_string());
        output.push(':');
        output.push_str(&spelling);
        output.push(';');
        output.push_str(&component.disambiguator.to_string());
        output.push_str("]/");
    }
    Ok(output)
}

fn unknown_wit_item_diagnostic(
    path: &ParsedUsePath,
    view: &WitView,
    location: Location,
    package_identity: &str,
    symbols: &Interner,
) -> Result<Diagnostic, PackageScopesError> {
    let name = path
        .segments
        .last()
        .copied()
        .map(|name| symbols.resolve(name).map(|name| name.to_string()))
        .transpose()?
        .unwrap_or_default();
    let mut interfaces = view.interfaces.values().collect::<Vec<_>>();
    interfaces.sort_by_key(|interface| interface.wit.index());
    let candidates = rank_unknown_wit_item_candidates(
        &name,
        interfaces
            .into_iter()
            .map(|interface| canonical_wit_path_name(&view.model.interfaces[interface.wit].name)),
    );
    let mut diagnostic = use_binding_diagnostic(
        Code::UnknownWitItem,
        Severity::Error,
        format!(
            "WIT package `{}` has no interface named `{name}`",
            path.package_identity
        ),
        "unknown WIT item",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("name".to_owned(), Value::String(name));
    diagnostic.data.insert(
        "candidates".to_owned(),
        Value::Array(candidates.iter().cloned().map(Value::String).collect()),
    );
    if !candidates.is_empty() {
        diagnostic
            .push_child(Child {
                kind: ChildKind::Help,
                message: format!(
                    "similar interfaces: {}",
                    candidates
                        .iter()
                        .map(|candidate| format!("`{candidate}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                location: None,
            })
            .expect("diagnostics without a source snapshot accept help children");
    }
    Ok(diagnostic)
}

fn wit_item_shadowed_diagnostic(
    interface: &ViewInterface,
    location: Location,
    package_identity: &str,
    symbols: &Interner,
) -> Result<Diagnostic, PackageScopesError> {
    let interface_name = symbols.resolve(interface.sai_name)?;
    let descriptions = interface
        .shadowed
        .iter()
        .map(|shadow| {
            if let Some(resource) = &shadow.resource {
                format!(
                    "static function `{}` of resource `{resource}` is shadowed by its constructor",
                    shadow.wit_name
                )
            } else {
                format!(
                    "WIT item `{}` is shadowed by the winning item",
                    shadow.wit_name
                )
            }
        })
        .collect::<Vec<_>>();
    let mut diagnostic = use_binding_diagnostic(
        Code::WitItemShadowed,
        Severity::Warning,
        format!(
            "some items of imported interface `{interface_name}` are inaccessible: {}",
            descriptions.join("; ")
        ),
        "shadowed WIT item",
        location,
        package_identity,
    );
    diagnostic.data.insert(
        "interface".to_owned(),
        Value::String(interface_name.to_string()),
    );
    diagnostic.data.insert(
        "shadowed".to_owned(),
        Value::Array(descriptions.into_iter().map(Value::String).collect()),
    );
    Ok(diagnostic)
}

/// Names that can be shadowed by a module-level declaration or module alias.
///
/// Keep this list in sync with spec/16 §16.4. Reserved type names are
/// deliberately omitted: declarations and imports using them receive
/// `RESERVED_TYPE_NAME` instead of `SHADOWS_PRELUDE`.
fn is_shadowable_prelude_name(name: &str) -> bool {
    matches!(
        name,
        "Array"
            | "Str"
            | "Slice"
            | "SliceMut"
            | "Option"
            | "Some"
            | "None"
            | "Result"
            | "Ok"
            | "Err"
            | "Ordering"
            | "String"
            | "Vec"
            | "Bytes"
            | "Box"
            | "Copy"
            | "Clone"
            | "Default"
            | "PartialEq"
            | "Eq"
            | "PartialOrd"
            | "Ord"
            | "Hash"
            | "From"
            | "TryFrom"
            | "Add"
            | "Sub"
            | "Mul"
            | "Div"
            | "Rem"
            | "Neg"
            | "BitAnd"
            | "BitOr"
            | "BitXor"
            | "BitNot"
            | "Index"
            | "IndexMut"
            | "Fn"
            | "FnMut"
            | "FnOnce"
            | "Drop"
            | "IntoIterator"
            | "Iterator"
            | "FromIterator"
            | "Format"
            | "ToString"
            | "Future"
            | "Stream"
            | "Arbitrary"
            | "panic"
            | "unreachable"
    )
}

/// The canonical definition path for prelude names that can denote ordinary
/// items. Built-in `Array` and the prelude variants are not importable as
/// module-level items, but their paths are included for exactness.
fn prelude_item_path(name: &str) -> Option<(&'static str, &'static [(char, &'static str)])> {
    match name {
        "Str" => Some(("sai:core", &[('m', "str"), ('t', "Str")])),
        "Slice" => Some(("sai:core", &[('m', "slice"), ('t', "Slice")])),
        "SliceMut" => Some(("sai:core", &[('m', "slice"), ('t', "SliceMut")])),
        "Option" => Some(("sai:core", &[('m', "option"), ('t', "Option")])),
        "Some" => Some((
            "sai:core",
            &[('m', "option"), ('t', "Option"), ('r', "Some")],
        )),
        "None" => Some((
            "sai:core",
            &[('m', "option"), ('t', "Option"), ('r', "None")],
        )),
        "Result" => Some(("sai:core", &[('m', "result"), ('t', "Result")])),
        "Ok" => Some(("sai:core", &[('m', "result"), ('t', "Result"), ('r', "Ok")])),
        "Err" => Some((
            "sai:core",
            &[('m', "result"), ('t', "Result"), ('r', "Err")],
        )),
        "Ordering" => Some(("sai:core", &[('m', "cmp"), ('t', "Ordering")])),
        "String" => Some(("sai:alloc", &[('m', "string"), ('t', "String")])),
        "Vec" => Some(("sai:alloc", &[('m', "vec"), ('t', "Vec")])),
        "Bytes" => Some(("sai:alloc", &[('m', "vec"), ('t', "Bytes")])),
        "Box" => Some(("sai:alloc", &[('m', "boxed"), ('t', "Box")])),
        "Copy" => Some(("sai:core", &[('m', "marker"), ('t', "Copy")])),
        "Clone" => Some(("sai:core", &[('m', "clone"), ('t', "Clone")])),
        "Default" => Some(("sai:core", &[('m', "default"), ('t', "Default")])),
        "PartialEq" => Some(("sai:core", &[('m', "cmp"), ('t', "PartialEq")])),
        "Eq" => Some(("sai:core", &[('m', "cmp"), ('t', "Eq")])),
        "PartialOrd" => Some(("sai:core", &[('m', "cmp"), ('t', "PartialOrd")])),
        "Ord" => Some(("sai:core", &[('m', "cmp"), ('t', "Ord")])),
        "Hash" => Some(("sai:core", &[('m', "hash"), ('t', "Hash")])),
        "From" => Some(("sai:core", &[('m', "convert"), ('t', "From")])),
        "TryFrom" => Some(("sai:core", &[('m', "convert"), ('t', "TryFrom")])),
        "Add" => Some(("sai:core", &[('m', "ops"), ('t', "Add")])),
        "Sub" => Some(("sai:core", &[('m', "ops"), ('t', "Sub")])),
        "Mul" => Some(("sai:core", &[('m', "ops"), ('t', "Mul")])),
        "Div" => Some(("sai:core", &[('m', "ops"), ('t', "Div")])),
        "Rem" => Some(("sai:core", &[('m', "ops"), ('t', "Rem")])),
        "Neg" => Some(("sai:core", &[('m', "ops"), ('t', "Neg")])),
        "BitAnd" => Some(("sai:core", &[('m', "ops"), ('t', "BitAnd")])),
        "BitOr" => Some(("sai:core", &[('m', "ops"), ('t', "BitOr")])),
        "BitXor" => Some(("sai:core", &[('m', "ops"), ('t', "BitXor")])),
        "BitNot" => Some(("sai:core", &[('m', "ops"), ('t', "BitNot")])),
        "Index" => Some(("sai:core", &[('m', "ops"), ('t', "Index")])),
        "IndexMut" => Some(("sai:core", &[('m', "ops"), ('t', "IndexMut")])),
        "Fn" => Some(("sai:core", &[('m', "ops"), ('t', "Fn")])),
        "FnMut" => Some(("sai:core", &[('m', "ops"), ('t', "FnMut")])),
        "FnOnce" => Some(("sai:core", &[('m', "ops"), ('t', "FnOnce")])),
        "Drop" => Some(("sai:core", &[('m', "ops"), ('t', "Drop")])),
        "IntoIterator" => Some(("sai:core", &[('m', "iter"), ('t', "IntoIterator")])),
        "Iterator" => Some(("sai:core", &[('m', "iter"), ('t', "Iterator")])),
        "FromIterator" => Some(("sai:core", &[('m', "iter"), ('t', "FromIterator")])),
        "Format" => Some(("sai:core", &[('m', "fmt"), ('t', "Format")])),
        "ToString" => Some(("sai:alloc", &[('m', "fmt"), ('t', "ToString")])),
        "Future" => Some(("sai:core", &[('m', "future"), ('t', "Future")])),
        "Stream" => Some(("sai:core", &[('m', "future"), ('t', "Stream")])),
        "Arbitrary" => Some(("sai:core", &[('m', "testing"), ('t', "Arbitrary")])),
        "panic" => Some(("sai:core", &[('m', "panic"), ('v', "panic")])),
        "unreachable" => Some(("sai:core", &[('m', "panic"), ('v', "unreachable")])),
        "Array" => None,
        _ => None,
    }
}

fn is_same_prelude_entity(
    name: &str,
    res: Res,
    package_identity: &str,
    def_paths: &DefPathInterner,
    symbols: &Interner,
) -> Result<bool, PackageScopesError> {
    let Some((prelude_package, expected_path)) = prelude_item_path(name) else {
        return Ok(false);
    };
    if package_identity != prelude_package {
        return Ok(false);
    }
    let Res::Def(_, def_id) = res else {
        return Ok(false);
    };
    let Some(path) = def_paths.resolve_def_id(def_id)? else {
        return Ok(false);
    };
    if path.data().len() != expected_path.len() {
        return Ok(false);
    }
    for (actual, (expected_kind, expected_name)) in path.data().iter().zip(expected_path) {
        let (actual_kind, actual_name) = match actual.data {
            DefPathData::Module(name) => ('m', name),
            DefPathData::TypeNs(name) => ('t', name),
            DefPathData::ValueNs(name) => ('v', name),
            DefPathData::Variant(name) => ('r', name),
            _ => return Ok(false),
        };
        if actual.disambiguator != 0
            || actual_kind != *expected_kind
            || symbols.resolve(actual_name)?.as_ref() != *expected_name
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn use_declaration_range(
    entry: &UseEntry,
    input: &FilteredModule<'_>,
) -> Result<TextRange, PackageScopesError> {
    let file = input.filtered.item_tree.file;
    let syntax = input
        .ast_ids
        .pointer(entry.ast_id)
        .and_then(|pointer| pointer.resolve(file, input.root))
        .ok_or(PackageScopesError::MissingAstNode)?;
    let use_decl = ast::UseDecl::cast(syntax).ok_or(PackageScopesError::MissingAstNode)?;
    Ok(use_decl.syntax().text_range())
}

fn pub_use_without_items_diagnostic(location: Location, package_identity: &str) -> Diagnostic {
    use_binding_diagnostic(
        Code::PubUseWithoutItems,
        Severity::Error,
        "`pub use` requires an item list",
        "public use",
        location,
        package_identity,
    )
}

fn interface_conflicts_with_module_file(
    module: &ModuleData,
    interface_name: Symbol,
    symbols: &Interner,
) -> Result<bool, PackageScopesError> {
    if interface_name.is_error() {
        return Ok(false);
    }
    let name = symbols.resolve(interface_name)?;
    Ok(matches!(
        module.children.get(name.as_ref()),
        Some(ChildEntry::Module(_) | ChildEntry::Both(_, _))
    ))
}

fn use_binding_name_range(
    entry: &UseEntry,
    input: &FilteredModule<'_>,
    parsed: &ParsedUsePath,
    package_path_range: TextRange,
    symbols: &Interner,
) -> Result<TextRange, PackageScopesError> {
    let file = input.filtered.item_tree.file;
    let syntax = input
        .ast_ids
        .pointer(entry.ast_id)
        .and_then(|pointer| pointer.resolve(file, input.root))
        .ok_or(PackageScopesError::MissingAstNode)?;
    let use_decl = ast::UseDecl::cast(syntax).ok_or(PackageScopesError::NameMismatch)?;
    if entry.alias.is_some() {
        return use_decl
            .alias()
            .and_then(|alias| alias.name())
            .map(|name| name.syntax().text_range())
            .ok_or(PackageScopesError::MissingName);
    }

    let spelling = if let Some(segment) = parsed.segments.last() {
        symbols.resolve(*segment)?.to_string()
    } else {
        parsed
            .package_identity
            .rsplit_once(':')
            .map(|(_, package)| package.to_owned())
            .ok_or(PackageScopesError::NameMismatch)?
    };
    let relative_start = if parsed.segments.is_empty() {
        entry.pkg_path.rfind(':')
    } else {
        entry
            .pkg_path
            .rfind('/')
            .or_else(|| entry.pkg_path.rfind(':'))
    }
    .and_then(|offset| offset.checked_add(1))
    .ok_or(PackageScopesError::InvalidSourceRange)?;
    if entry.pkg_path.get(relative_start..) != Some(spelling.as_str()) {
        return Err(PackageScopesError::NameMismatch);
    }

    let start = package_path_range
        .start()
        .raw()
        .checked_add(
            u32::try_from(relative_start).map_err(|_| PackageScopesError::InvalidSourceRange)?,
        )
        .ok_or(PackageScopesError::InvalidSourceRange)?;
    let end = start
        .checked_add(
            u32::try_from(spelling.len()).map_err(|_| PackageScopesError::InvalidSourceRange)?,
        )
        .ok_or(PackageScopesError::InvalidSourceRange)?;
    TextRange::new(TextSize::new(start), TextSize::new(end))
        .ok_or(PackageScopesError::InvalidSourceRange)
}

fn push_import_binding(
    module_scopes: &mut Phase1ModuleScopes,
    entry: &UseEntry,
    item_index: Option<u32>,
    name: Symbol,
    name_span: Span,
    res: Res,
    test_only: bool,
    keep_test_only_resolution: bool,
    inactive: bool,
    retain_for_conflicts: bool,
) -> Result<ImportIndex, PackageScopesError> {
    let import = ImportIndex(
        u32::try_from(module_scopes.imports.len())
            .map_err(|_| PackageScopesError::TooManyDefinitions)?,
    );
    module_scopes.imports.push(ImportBinding {
        use_ast_id: entry.ast_id,
        item_index,
        name,
        name_span,
        res: if keep_test_only_resolution {
            Res::TestOnly(import)
        } else {
            res
        },
        is_pub: entry.is_pub,
        test_only,
        inactive,
        retain_for_conflicts,
    });
    Ok(import)
}

fn find_package_use_requirement<'a>(
    requirements: Option<&'a [PackageUseRequirement]>,
    identity: &str,
    current_package_identity: &str,
) -> Option<&'a PackageUseRequirement> {
    if identity == current_package_identity || matches!(identity, "sai:core" | "sai:alloc") {
        return None;
    }
    requirements?
        .iter()
        .find(|requirement| requirement.identity == identity)
}

fn package_identity_candidates(
    requirements: &[PackageUseRequirement],
    identity: &str,
) -> Vec<String> {
    let mut candidates = requirements
        .iter()
        .filter_map(|requirement| {
            let distance = damerau_levenshtein(identity, &requirement.identity);
            (distance <= 2).then_some((
                distance,
                requirement.declaration_order,
                requirement.identity.as_str(),
            ))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.as_bytes().cmp(right.2.as_bytes()))
    });
    candidates
        .into_iter()
        .take(10)
        .map(|(_, _, identity)| identity.to_owned())
        .collect()
}

fn unknown_package_diagnostic(
    location: Location,
    identity: &str,
    candidates: &[String],
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = use_binding_diagnostic(
        Code::UnknownPackage,
        Severity::Error,
        format!("unknown package `{identity}`"),
        "unknown package",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("name".to_owned(), Value::String(identity.to_owned()));
    diagnostic.data.insert(
        "candidates".to_owned(),
        Value::Array(candidates.iter().cloned().map(Value::String).collect()),
    );
    if !candidates.is_empty() {
        let rendered = candidates
            .iter()
            .map(|candidate| format!("`{candidate}`"))
            .collect::<Vec<_>>()
            .join(", ");
        diagnostic
            .push_child(Child {
                kind: ChildKind::Help,
                message: format!("similar packages: {rendered}"),
                location: None,
            })
            .expect("a diagnostic without a workspace snapshot accepts help children");
    }
    diagnostic
}

fn dependency_feature_not_implemented_diagnostic(
    location: Location,
    identity: &str,
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = use_binding_diagnostic(
        Code::FeatureNotImplemented,
        Severity::Error,
        format!("stage 3 feature `dependencies` is not implemented for `{identity}`"),
        "dependency feature",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("stage".to_owned(), Value::Integer(3));
    diagnostic.data.insert(
        "feature".to_owned(),
        Value::String("dependencies".to_owned()),
    );
    diagnostic
}

fn stage_feature_not_implemented_diagnostic(
    stage: u32,
    feature: &str,
    identity: &str,
    location: Location,
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = use_binding_diagnostic(
        Code::FeatureNotImplemented,
        Severity::Error,
        format!("stage {stage} feature `{feature}` is not implemented for `{identity}`"),
        "feature not implemented",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("stage".to_owned(), Value::Integer(u128::from(stage)));
    diagnostic
        .data
        .insert("feature".to_owned(), Value::String(feature.to_owned()));
    diagnostic
}

fn inactive_dependency_diagnostic(
    location: Location,
    identity: &str,
    target: &str,
    allowed_targets: &[String],
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = use_binding_diagnostic(
        Code::InactiveDependency,
        Severity::Error,
        format!("dependency `{identity}` is inactive for target `{target}`"),
        "inactive dependency",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("dependency".to_owned(), Value::String(identity.to_owned()));
    diagnostic
        .data
        .insert("target".to_owned(), Value::String(target.to_owned()));
    diagnostic.data.insert(
        "only".to_owned(),
        Value::Array(allowed_targets.iter().cloned().map(Value::String).collect()),
    );
    let target_list = allowed_targets
        .iter()
        .map(|target| format!("`{target}`"))
        .collect::<Vec<_>>()
        .join(", ");
    diagnostic
        .push_child(Child {
            kind: ChildKind::Help,
            message: format!(
                "this dependency is available only for {target_list}; add a matching `@target(...)` to this `use` and the items that need it"
            ),
            location: None,
        })
        .expect("a diagnostic without a workspace snapshot accepts help children");
    diagnostic
}

fn test_dependency_outside_test_diagnostic(
    location: Location,
    identity: &str,
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = use_binding_diagnostic(
        Code::TestDependencyOutsideTest,
        Severity::Error,
        format!("test dependency `{identity}` cannot be publicly re-exported"),
        "test dependency use",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("dependency".to_owned(), Value::String(identity.to_owned()));
    diagnostic
}

fn test_dependency_unavailable_diagnostic(
    location: Location,
    identity: &str,
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = use_binding_diagnostic(
        Code::TestDependencyUnavailable,
        Severity::Error,
        format!("test dependency `{identity}` is unavailable because this package is not the root"),
        "test dependency use",
        location,
        package_identity,
    );
    diagnostic
        .data
        .insert("dependency".to_owned(), Value::String(identity.to_owned()));
    diagnostic
        .push_child(Child {
            kind: ChildKind::Help,
            message:
                "test dependencies are available only for the root package; run `sai test` in this package's directory"
                    .to_owned(),
            location: None,
        })
        .expect("a diagnostic without a workspace snapshot accepts help children");
    diagnostic
}

fn use_binding_diagnostic(
    code: Code,
    severity: Severity,
    message: impl Into<String>,
    primary_label: &str,
    location: Location,
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(code, severity, message, Some(location));
    diagnostic.primary_label = primary_label.to_owned();
    diagnostic.package = Some(package_identity.to_owned());
    diagnostic
}

struct ExportCandidate {
    module_path: String,
    source_offset: u32,
    name: String,
    def_id: LocalDefId,
    location: Location,
}

fn canonical_module_path(
    module: &ModuleData,
    symbols: &Interner,
) -> Result<String, PackageScopesError> {
    module
        .path
        .iter()
        .map(|symbol| symbols.resolve(*symbol).map(|name| name.to_string()))
        .collect::<Result<Vec<_>, _>>()
        .map(|segments| segments.join("/"))
        .map_err(Into::into)
}

fn validate_export_name_tree(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    module_level: bool,
    input: &FilteredModule<'_>,
    snapshot: &sai_vfs::WorkspaceSnapshot,
    package_identity: &str,
    symbols: &Interner,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Option<ValidatedExportName>, PackageScopesError> {
    let target = sai_hir::item_tree::entry_attribute_target(
        entry,
        module_level,
        input.source.id(),
        input.root,
        input.ast_ids,
    )
    .map_err(PackageScopesError::TargetFilter)?;
    let validated = validate_export_name(&entry.raw_attrs, target, symbols, snapshot)?;
    suppress_export_name_feature_gate(&entry.raw_attrs, diagnostics);
    for mut diagnostic in validated.diagnostics {
        diagnostic.package = Some(package_identity.to_owned());
        diagnostics.push(diagnostic);
    }
    for child in &entry.children {
        validate_export_name_tree(
            child,
            false,
            input,
            snapshot,
            package_identity,
            symbols,
            diagnostics,
        )?;
    }
    Ok(validated.export_name)
}

fn validate_export_name_on_use(
    attributes: &[sai_hir::item_tree::RawAttr],
    snapshot: &sai_vfs::WorkspaceSnapshot,
    package_identity: &str,
    symbols: &Interner,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), PackageScopesError> {
    let mut target = AttributeTarget::new(TargetKind::Use);
    target.module_level = true;
    let validated = validate_export_name(attributes, Some(target), symbols, snapshot)?;
    suppress_export_name_feature_gate(attributes, diagnostics);
    for mut diagnostic in validated.diagnostics {
        diagnostic.package = Some(package_identity.to_owned());
        diagnostics.push(diagnostic);
    }
    Ok(())
}

/// Removes Stage 0 target-filter gate diagnostics for valid `@export_name`
/// attributes, whose supported validation is performed by Phase 1.
pub fn suppress_export_name_feature_gate(
    attributes: &[sai_hir::item_tree::RawAttr],
    diagnostics: &mut Vec<Diagnostic>,
) {
    let export_attribute_spans = attributes
        .iter()
        .filter(|attribute| attribute.name == AttrName::ExportName && !attribute.has_error)
        .map(|attribute| attribute.span)
        .collect::<Vec<_>>();
    diagnostics.retain(|diagnostic| {
        !(diagnostic.code == Code::FeatureNotImplemented
            && matches!(
                diagnostic.data.get("feature"),
                Some(Value::String(feature)) if feature == "attribute @export_name"
            )
            && diagnostic
                .primary()
                .is_some_and(|primary| export_attribute_spans.contains(&primary.span)))
    });
}

fn collect_export_candidate(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    def_id: LocalDefId,
    module_path: &str,
    input: &FilteredModule<'_>,
    symbols: &Interner,
    export_name: Option<ValidatedExportName>,
) -> Result<Option<ExportCandidate>, PackageScopesError> {
    if entry.name.is_error() {
        return Ok(None);
    }
    let (name, location) = if let Some(export_name) = export_name {
        (
            export_name.value,
            source_location(input, export_name.string_span.range)?,
        )
    } else {
        let (_, location) = declaration_name_location(entry, input)?;
        (symbols.resolve(entry.name)?.to_string(), location)
    };
    let source_offset = location.span.range.start().raw();
    Ok(Some(ExportCandidate {
        module_path: module_path.to_owned(),
        source_offset,
        name,
        def_id,
        location,
    }))
}

fn collect_exports(
    mut candidates: Vec<ExportCandidate>,
    snapshot: &sai_vfs::WorkspaceSnapshot,
    package_identity: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<BTreeMap<String, LocalDefId>, PackageScopesError> {
    candidates.sort_by(|left, right| {
        left.module_path
            .as_bytes()
            .cmp(right.module_path.as_bytes())
            .then_with(|| left.source_offset.cmp(&right.source_offset))
    });

    let mut exports = BTreeMap::new();
    let mut first_by_name = BTreeMap::<String, Location>::new();
    for candidate in candidates {
        let first = first_by_name.get(&candidate.name).cloned();
        if first.is_none() {
            first_by_name.insert(candidate.name.clone(), candidate.location.clone());
            exports.insert(candidate.name.clone(), candidate.def_id);
        }
        if first.is_some() || candidate.name == "memory" {
            let mut diagnostic = Diagnostic::new(
                Code::DuplicateExportName,
                Severity::Error,
                format!("export name `{}` is not unique", candidate.name),
                Some(candidate.location),
            );
            diagnostic.primary_label = if candidate.name == "memory" {
                "reserved export name"
            } else {
                "duplicate export name"
            }
            .to_owned();
            diagnostic.package = Some(package_identity.to_owned());
            diagnostic = diagnostic
                .with_workspace_snapshot(snapshot)
                .map_err(|_| PackageScopesError::InvalidSourceRange)?;
            if let Some(location) = first {
                diagnostic
                    .push_related(Related::DeclaredHere {
                        location,
                        what: "first export with this name".to_owned(),
                    })
                    .map_err(|_| PackageScopesError::InvalidSourceRange)?;
            }
            if candidate.name == "memory" {
                diagnostic
                    .push_child(Child {
                        kind: ChildKind::Note,
                        message: "linear memory is exported under the name `memory`".to_owned(),
                        location: None,
                    })
                    .map_err(|_| PackageScopesError::InvalidSourceRange)?;
            }
            diagnostics.push(diagnostic);
        }
    }
    Ok(exports)
}

fn validate_module_input(
    module_id: super::ModuleId,
    file: FileId,
    input: &FilteredModule<'_>,
    snapshot: &sai_vfs::WorkspaceSnapshot,
) -> Result<(), PackageScopesError> {
    let item_tree = &input.filtered.item_tree;
    let snapshot_file = snapshot.file(file);
    if item_tree.file != file
        || !item_tree.matches_ast_ids(input.ast_ids)
        || !input.ast_ids.matches_root(file, input.root)
        || input.source.id() != file
        || !syntax_matches_source(input.root.green(), input.source.text())
        || snapshot_file.is_none_or(|snapshot_file| {
            snapshot_file.path() != input.source_ref.path
                || snapshot_file.package() != input.source_ref.package.as_deref()
                || snapshot_file.document_version() != input.source_ref.snapshot
                || snapshot_file.source().text() != input.source.text()
        })
    {
        return Err(PackageScopesError::InvalidModuleInput(module_id));
    }
    Ok(())
}

fn syntax_matches_source(root: &GreenNode, source: &str) -> bool {
    fn consume(source: &str, offset: &mut usize, text: &str) -> bool {
        let Some(end) = offset.checked_add(text.len()) else {
            return false;
        };
        let Some(source_text) = source.get(*offset..end) else {
            return false;
        };
        if source_text != text {
            return false;
        }
        *offset = end;
        true
    }

    fn matches_node(node: &GreenNode, source: &str, offset: &mut usize) -> bool {
        for child in node.children() {
            match child {
                GreenElement::Node(child) => {
                    if !matches_node(child, source, offset) {
                        return false;
                    }
                }
                GreenElement::Token(token) => {
                    for trivia in token.leading_trivia() {
                        if !consume(source, offset, trivia.text()) {
                            return false;
                        }
                    }
                    if !consume(source, offset, token.text()) {
                        return false;
                    }
                    for trivia in token.trailing_trivia() {
                        if !consume(source, offset, trivia.text()) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    let mut offset = 0;
    matches_node(root, source, &mut offset) && offset == source.len()
}

fn collect_interface_members(
    interface: &sai_hir::item_tree::ItemTreeEntry,
    interface_id: LocalDefId,
    input: &FilteredModule<'_>,
    target_cfg: &TargetCfg,
    package_identity: &str,
    diagnostics: &mut Vec<Diagnostic>,
    symbols: &Interner,
    def_paths: &DefPathInterner,
) -> Result<InterfaceScope, PackageScopesError> {
    let mut children = Vec::new();
    let mut retained_entries = Vec::new();
    for (index, entry) in interface.children.iter().enumerate() {
        let Some(component) = interface_member_path_component(entry) else {
            continue;
        };
        let disambiguator =
            interface_member_path_disambiguator(interface, entry).map_err(|error| match error {
                sai_hir::item_tree::InterfaceMemberPathError::ItemTreeMismatch => {
                    PackageScopesError::NameMismatch
                }
                sai_hir::item_tree::InterfaceMemberPathError::TooManyDefinitions => {
                    PackageScopesError::TooManyDefinitions
                }
            })?;
        if !child_survives_target(entry, input, target_cfg)? {
            continue;
        }
        children.push((component, disambiguator));
        retained_entries.push(index);
    }

    let member_ids = def_paths.intern_children(interface_id, &children)?;
    if member_ids.len() != retained_entries.len() {
        return Err(PackageScopesError::InvalidModuleTree);
    }

    let mut members = HashMap::new();
    let mut declared_locations = HashMap::new();
    let interface_visibility = interface.vis;
    for (child_index, member_id) in retained_entries.into_iter().zip(member_ids) {
        let entry = interface
            .children
            .get(child_index)
            .ok_or(PackageScopesError::InvalidModuleTree)?;
        let Some(kind) = interface_member_def_kind(entry.kind) else {
            return Err(PackageScopesError::InvalidModuleTree);
        };
        bind_interface_member(
            entry,
            kind,
            member_id,
            input,
            package_identity,
            &mut members,
            &mut declared_locations,
            diagnostics,
            symbols,
            interface_visibility,
        )?;
    }

    Ok(InterfaceScope { members })
}

fn interface_member_def_kind(kind: ItemTreeKind) -> Option<DefKind> {
    Some(match kind {
        ItemTreeKind::Struct => DefKind::Struct,
        ItemTreeKind::Alias => DefKind::Alias,
        ItemTreeKind::Refined => DefKind::Refined,
        ItemTreeKind::Enum => DefKind::Enum,
        ItemTreeKind::Resource => DefKind::Resource,
        ItemTreeKind::InterfaceFn => DefKind::Fn,
        _ => return None,
    })
}

fn bind_interface_member(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    kind: DefKind,
    local_def_id: LocalDefId,
    input: &FilteredModule<'_>,
    package_identity: &str,
    members: &mut HashMap<Symbol, Binding>,
    declared_locations: &mut HashMap<Symbol, Location>,
    diagnostics: &mut Vec<Diagnostic>,
    symbols: &Interner,
    visibility: Visibility,
) -> Result<(), PackageScopesError> {
    if entry.name.is_error() {
        return Ok(());
    }
    let name = symbols.resolve(entry.name)?;
    let (name_span, location) = declaration_name_location(entry, input)?;
    if is_reserved_type_name(name.as_ref()) {
        diagnostics.push(declaration_diagnostic(
            Code::ReservedTypeName,
            format!("`{name}` is a reserved type name"),
            "reserved name",
            location,
            package_identity,
        ));
        return Ok(());
    }
    if let Some(previous) = declared_locations.get(&entry.name) {
        let mut diagnostic = declaration_diagnostic(
            Code::DuplicateBinding,
            format!("`{name}` is declared more than once in this interface"),
            "duplicate declaration",
            location,
            package_identity,
        );
        diagnostic
            .push_related(Related::DeclaredHere {
                location: previous.clone(),
                what: "first declaration".to_owned(),
            })
            .expect("diagnostics without a source snapshot accept related locations");
        diagnostics.push(diagnostic);
        return Ok(());
    }

    declared_locations.insert(entry.name, location);
    members.insert(
        entry.name,
        Binding {
            res: Res::Def(kind, local_def_id.to_def_id()),
            name_span,
            origin: BindingOrigin::Decl,
            visibility,
        },
    );
    Ok(())
}

fn bind_declaration(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    kind: DefKind,
    local_def_id: LocalDefId,
    input: &FilteredModule<'_>,
    package_identity: &str,
    def_paths: &DefPathInterner,
    module_scopes: &mut Phase1ModuleScopes,
    declared_locations: &mut HashMap<Symbol, Location>,
    diagnostics: &mut Vec<Diagnostic>,
    symbols: &Interner,
    visibility: Visibility,
) -> Result<(), PackageScopesError> {
    if entry.name.is_error() {
        return Ok(());
    }
    let name = symbols.resolve(entry.name)?;
    let (name_span, location) = declaration_name_location(entry, input)?;
    if is_reserved_type_name(name.as_ref()) {
        diagnostics.push(declaration_diagnostic(
            Code::ReservedTypeName,
            format!("`{name}` is a reserved type name"),
            "reserved name",
            location,
            package_identity,
        ));
        return Ok(());
    }
    if let Some(previous) = declared_locations.get(&entry.name) {
        let mut diagnostic = declaration_diagnostic(
            Code::DuplicateBinding,
            format!("`{name}` is declared more than once in this module"),
            "duplicate declaration",
            location,
            package_identity,
        );
        diagnostic
            .push_related(Related::DeclaredHere {
                location: previous.clone(),
                what: "first declaration".to_owned(),
            })
            .expect("diagnostics without a source snapshot accept related locations");
        diagnostics.push(diagnostic);
        return Ok(());
    }

    let res = Res::Def(kind, local_def_id.to_def_id());
    if is_shadowable_prelude_name(name.as_ref())
        && !is_same_prelude_entity(name.as_ref(), res, package_identity, def_paths, symbols)?
    {
        diagnostics.push(use_binding_diagnostic(
            Code::ShadowsPrelude,
            Severity::Warning,
            format!("module binding `{name}` shadows a prelude binding"),
            "prelude shadow",
            location.clone(),
            package_identity,
        ));
    }

    declared_locations.insert(entry.name, location);
    module_scopes.declared.insert(
        entry.name,
        Binding {
            res,
            name_span,
            origin: BindingOrigin::Decl,
            visibility,
        },
    );
    Ok(())
}

fn collect_test_name(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    module_path: &[DisambiguatedDefPathData],
    package: PackageId,
    input: &FilteredModule<'_>,
    disambiguators: &mut HashMap<DefPathData, u32>,
    test_names: &mut BTreeMap<String, Location>,
    diagnostics: &mut Vec<Diagnostic>,
    package_identity: &str,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
) -> Result<Option<OwnerId>, PackageScopesError> {
    let syntax = resolve_entry_syntax(entry, input)?;
    let (name, range) = match entry.kind {
        ItemTreeKind::Test => {
            let declaration =
                ast::TestDecl::cast(syntax).ok_or(PackageScopesError::NameMismatch)?;
            let Some(name) = declaration.name() else {
                return Ok(None);
            };
            (name.value().into_owned(), name.syntax().text_range())
        }
        ItemTreeKind::Property => {
            let declaration =
                ast::PropertyDecl::cast(syntax).ok_or(PackageScopesError::NameMismatch)?;
            let Some(name) = declaration.name() else {
                return Ok(None);
            };
            (name.value().into_owned(), name.syntax().text_range())
        }
        _ => return Err(PackageScopesError::NameMismatch),
    };
    if !entry.name.is_error() && symbols.resolve(entry.name)?.as_ref() != name {
        return Err(PackageScopesError::NameMismatch);
    }
    let location = source_location(input, range)?;
    let component = match entry.kind {
        ItemTreeKind::Test => DefPathData::Test(Arc::from(name.as_str())),
        ItemTreeKind::Property => DefPathData::Property(Arc::from(name.as_str())),
        _ => return Err(PackageScopesError::NameMismatch),
    };
    let disambiguator = next_disambiguator(disambiguators, component.clone())?;
    let owner = OwnerId {
        def_id: intern_path(
            package,
            module_path,
            component,
            disambiguator,
            packages,
            symbols,
            def_paths,
        )?,
    };

    if name.is_empty() || name.chars().any(char::is_control) {
        diagnostics.push(declaration_diagnostic(
            Code::InvalidTestName,
            "test and property names must be non-empty and contain no control characters",
            "invalid test name",
            location,
            package_identity,
        ));
        return Ok(Some(owner));
    }
    if let Some(previous) = test_names.get(&name) {
        let mut diagnostic = declaration_diagnostic(
            Code::DuplicateTestName,
            format!("test or property name `{name}` is already used in this module"),
            "duplicate test name",
            location,
            package_identity,
        );
        diagnostic
            .push_related(Related::DeclaredHere {
                location: previous.clone(),
                what: "first test or property with this name".to_owned(),
            })
            .expect("diagnostics without a source snapshot accept related locations");
        diagnostics.push(diagnostic);
    } else {
        test_names.insert(name, location);
    }
    Ok(Some(owner))
}

fn top_level_owner_kind(kind: ItemTreeKind) -> Option<TopLevelOwnerKind> {
    Some(match kind {
        ItemTreeKind::Function => TopLevelOwnerKind::Function,
        ItemTreeKind::Struct => TopLevelOwnerKind::Struct,
        ItemTreeKind::Alias => TopLevelOwnerKind::Alias,
        ItemTreeKind::Refined => TopLevelOwnerKind::Refined,
        ItemTreeKind::Enum => TopLevelOwnerKind::Enum,
        ItemTreeKind::Distinct => TopLevelOwnerKind::Distinct,
        ItemTreeKind::Resource => TopLevelOwnerKind::Resource,
        ItemTreeKind::Trait => TopLevelOwnerKind::Trait,
        ItemTreeKind::Const => TopLevelOwnerKind::Const,
        ItemTreeKind::Effect => TopLevelOwnerKind::Effect,
        ItemTreeKind::Interface => TopLevelOwnerKind::Interface,
        ItemTreeKind::World => TopLevelOwnerKind::World,
        _ => return None,
    })
}

fn binding_identity(kind: ItemTreeKind, name: Symbol) -> Option<(DefKind, DefPathData)> {
    Some(match kind {
        ItemTreeKind::Function => (DefKind::Fn, DefPathData::ValueNs(name)),
        ItemTreeKind::Struct => (DefKind::Struct, DefPathData::TypeNs(name)),
        ItemTreeKind::Alias => (DefKind::Alias, DefPathData::TypeNs(name)),
        ItemTreeKind::Refined => (DefKind::Refined, DefPathData::TypeNs(name)),
        ItemTreeKind::Enum => (DefKind::Enum, DefPathData::TypeNs(name)),
        ItemTreeKind::Distinct => (DefKind::Distinct, DefPathData::TypeNs(name)),
        ItemTreeKind::Resource => (DefKind::Resource, DefPathData::TypeNs(name)),
        ItemTreeKind::Trait => (DefKind::Trait, DefPathData::TypeNs(name)),
        ItemTreeKind::Const => (DefKind::Const, DefPathData::ValueNs(name)),
        ItemTreeKind::Effect => (DefKind::Effect, DefPathData::Effect(name)),
        ItemTreeKind::Interface => (DefKind::Interface, DefPathData::Interface(name)),
        ItemTreeKind::World => (DefKind::World, DefPathData::World(name)),
        ItemTreeKind::ExternFn => (DefKind::ExternFn, DefPathData::ValueNs(name)),
        _ => return None,
    })
}

fn extern_block_component(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    input: &FilteredModule<'_>,
    symbols: &Interner,
) -> Result<DefPathData, PackageScopesError> {
    let syntax = resolve_entry_syntax(entry, input)?;
    let declaration = ast::ExternBlock::cast(syntax).ok_or(PackageScopesError::NameMismatch)?;
    let abi_text = declaration
        .abi()
        .map(|literal| literal.value().into_owned())
        .unwrap_or_default();
    let abi = symbols.intern(&abi_text)?;
    let module = declaration
        .module()
        .and_then(|module| module.value())
        .map(|literal| symbols.intern(literal.value().as_ref()))
        .transpose()?;
    Ok(DefPathData::ExternBlock { abi, module })
}

fn child_survives_target(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    input: &FilteredModule<'_>,
    target_cfg: &TargetCfg,
) -> Result<bool, PackageScopesError> {
    let attrs = input
        .filtered
        .validated_attrs
        .get(&entry.ast_id)
        .ok_or(PackageScopesError::MissingAstNode)?;
    Ok(attrs
        .target
        .as_ref()
        .is_none_or(|(predicate, _)| predicate.matches(target_cfg)))
}

fn declaration_name_location(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    input: &FilteredModule<'_>,
) -> Result<(Span, Location), PackageScopesError> {
    let syntax = resolve_entry_syntax(entry, input)?;
    let range = match entry.kind {
        ItemTreeKind::Function | ItemTreeKind::ExternFn | ItemTreeKind::InterfaceFn => {
            ast::FnDecl::cast(syntax)
                .and_then(|declaration| declaration.name())
                .map(|name| name.syntax().text_range())
        }
        ItemTreeKind::Struct | ItemTreeKind::Alias | ItemTreeKind::Refined => {
            ast::TypeDecl::cast(syntax)
                .and_then(|declaration| declaration.name())
                .map(|name| name.syntax().text_range())
        }
        ItemTreeKind::Enum => ast::EnumDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Distinct => ast::DistinctDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Resource => ast::IfaceResource::cast(syntax.clone())
            .and_then(|declaration| declaration.name())
            .or_else(|| ast::ResourceDecl::cast(syntax).and_then(|declaration| declaration.name()))
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Trait => ast::TraitDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Const => ast::ConstDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Effect => ast::EffectDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Interface => ast::InterfaceDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::World => ast::WorldDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Test => ast::TestDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        ItemTreeKind::Property => ast::PropertyDecl::cast(syntax)
            .and_then(|declaration| declaration.name())
            .map(|name| name.syntax().text_range()),
        _ => None,
    }
    .ok_or(PackageScopesError::MissingName)?;
    let span = Span::new(input.filtered.item_tree.file, range);
    let location = source_location(input, range)?;
    Ok((span, location))
}

fn resolve_entry_syntax(
    entry: &sai_hir::item_tree::ItemTreeEntry,
    input: &FilteredModule<'_>,
) -> Result<SyntaxNode, PackageScopesError> {
    input
        .ast_ids
        .pointer(entry.ast_id)
        .and_then(|pointer| pointer.resolve(input.filtered.item_tree.file, input.root))
        .ok_or(PackageScopesError::MissingAstNode)
}

fn source_location(
    input: &FilteredModule<'_>,
    range: TextRange,
) -> Result<Location, PackageScopesError> {
    Location::from_decoded_source(
        input.source_ref.clone(),
        Span::new(input.filtered.item_tree.file, range),
        input.source,
    )
    .ok_or(PackageScopesError::InvalidSourceRange)
}

fn declaration_diagnostic(
    code: Code,
    message: impl Into<String>,
    primary_label: &str,
    primary: Location,
    package_identity: &str,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(code, Severity::Error, message, Some(primary));
    diagnostic.primary_label = primary_label.to_owned();
    diagnostic.package = Some(package_identity.to_owned());
    diagnostic
}

fn intern_path(
    package: PackageId,
    module_path: &[DisambiguatedDefPathData],
    component: DefPathData,
    disambiguator: u32,
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
) -> Result<LocalDefId, PackageScopesError> {
    let mut components = module_path.to_vec();
    components.push(DisambiguatedDefPathData {
        data: component,
        disambiguator,
    });
    let path = DefPath::new(package, components, packages, symbols)
        .map_err(PackageScopesError::DefPathValidation)?;
    Ok(def_paths.intern(path)?)
}

fn intern_module_def_path(
    package: PackageId,
    module_path: &[Symbol],
    packages: &PackageInterner,
    symbols: &Interner,
    def_paths: &DefPathInterner,
) -> Result<LocalDefId, PackageScopesError> {
    let components = module_path
        .iter()
        .copied()
        .map(|symbol| DisambiguatedDefPathData {
            data: DefPathData::Module(symbol),
            disambiguator: 0,
        })
        .collect();
    let path = DefPath::new(package, components, packages, symbols)
        .map_err(PackageScopesError::DefPathValidation)?;
    Ok(def_paths.intern(path)?)
}

fn next_disambiguator(
    disambiguators: &mut HashMap<DefPathData, u32>,
    component: DefPathData,
) -> Result<u32, PackageScopesError> {
    let disambiguator = disambiguators.entry(component).or_default();
    let current = *disambiguator;
    *disambiguator = disambiguator
        .checked_add(1)
        .ok_or(PackageScopesError::TooManyDefinitions)?;
    Ok(current)
}

fn is_reserved_type_name(name: &str) -> bool {
    matches!(
        name,
        "I8" | "I16"
            | "I32"
            | "I64"
            | "U8"
            | "U16"
            | "U32"
            | "U64"
            | "F32"
            | "F64"
            | "Bool"
            | "Byte"
            | "Char"
            | "ISize"
            | "USize"
            | "Int"
            | "UInt"
            | "Never"
            | "Send"
            | "Share"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModuleData, ModuleTree};
    use sai_hir::attrs::TargetCfg;
    use sai_hir::item_tree::{ItemTree, TargetFilterResult};
    use sai_intern::PackageInterner;
    use sai_package::{mvs::MvsPackageVersion, version::Version};
    use sai_syntax::{Parse, ast};
    use sai_vfs::{SnapshotFile, WorkspaceSnapshot};
    use sai_wit::{
        WitIndexVec, WitInterface, WitItem, WitItemKind, WitPackage, WitPackageName, WitUnit,
        WitView, WitWorld, load_embedded_wasi_package,
    };
    use std::sync::Arc;

    #[test]
    fn primitive_resolutions_preserve_each_canonical_variant() {
        let primitives = [
            PrimTy::I8,
            PrimTy::I16,
            PrimTy::I32,
            PrimTy::I64,
            PrimTy::U8,
            PrimTy::U16,
            PrimTy::U32,
            PrimTy::U64,
            PrimTy::ISize,
            PrimTy::USize,
            PrimTy::F32,
            PrimTy::F64,
            PrimTy::Bool,
            PrimTy::Byte,
            PrimTy::Char,
            PrimTy::Never,
            PrimTy::Array,
        ];
        let resolutions: HashSet<_> = primitives.into_iter().map(Res::PrimTy).collect();

        assert_eq!(resolutions.len(), primitives.len());
        assert!(resolutions.contains(&Res::PrimTy(PrimTy::I64)));
        assert!(resolutions.contains(&Res::PrimTy(PrimTy::Array)));
        assert_ne!(
            Res::PrimTy(PrimTy::I64),
            Res::PrimTy(PrimTy::Array),
            "the integer alias and structural array constructor stay distinct"
        );

        let path = PathRes {
            base: Res::PrimTy(PrimTy::I64),
            resolved_segments: 1,
            segment_count: 1,
        };
        assert_eq!(path.base, Res::PrimTy(PrimTy::I64));
    }

    #[test]
    fn unknown_wit_item_suggestions_use_unicode_scalar_distance_and_threshold() {
        let name = "猫犬鳥abc";
        let candidates = [
            "犬猫鳥abc",
            "猫犬鳥abx",
            "猫犬鳥axy",
            "猫犬鳥xyz",
            "delta",
            "epsilon",
        ]
        .map(str::to_owned);

        assert_eq!(
            rank_unknown_wit_item_candidates(name, candidates),
            ["犬猫鳥abc", "猫犬鳥abx", "猫犬鳥axy"].map(str::to_owned),
            "the six-scalar written name has threshold two even though it occupies twelve UTF-8 bytes; transposition counts as one edit"
        );
    }

    #[test]
    fn unknown_wit_item_suggestions_are_capped_at_ten_in_declaration_order() {
        let name = "z".repeat(30);
        let candidates = (b'a'..=b'l')
            .map(|first| format!("{}{}", char::from(first), "z".repeat(29)))
            .collect::<Vec<_>>();
        let expected = candidates.iter().take(10).cloned().collect::<Vec<_>>();

        assert_eq!(
            rank_unknown_wit_item_candidates(&name, candidates),
            expected
        );
    }

    struct Fixture {
        package: PackageId,
        packages: PackageInterner,
        symbols: Interner,
        file: FileId,
        snapshot: WorkspaceSnapshot,
        source: SourceFile,
        parsed: Parse,
        ast_ids: ast::AstIdMap,
        filtered: TargetFilterResult,
        target_cfg: TargetCfg,
    }

    struct ForeignScopeFixture {
        visible_identity: String,
        tree: ModuleTree,
        scopes: Phase1PackageScopes,
        codec_def_id: DefId,
        root_codec_def_id: DefId,
        terminal_input_def_id: DefId,
        def_paths: DefPathInterner,
    }

    impl ForeignScopeFixture {
        fn new(consumer: &Fixture) -> Self {
            let package = consumer
                .packages
                .intern("acme:foreign#1")
                .expect("foreign package key interns");
            let def_paths = DefPathInterner::new(package, &consumer.packages, &consumer.symbols)
                .expect("foreign definition path interner");
            let api = consumer.symbols.intern("api").expect("module name interns");
            let alpha = consumer
                .symbols
                .intern("alpha")
                .expect("module name interns");
            let zebra = consumer
                .symbols
                .intern("zebra")
                .expect("module name interns");
            let root_id = intern_module_def_path(
                package,
                &[],
                &consumer.packages,
                &consumer.symbols,
                &def_paths,
            )
            .expect("foreign root definition path");
            let api_id = intern_module_def_path(
                package,
                &[api],
                &consumer.packages,
                &consumer.symbols,
                &def_paths,
            )
            .expect("foreign module definition path");
            let alpha_id = intern_module_def_path(
                package,
                &[api, alpha],
                &consumer.packages,
                &consumer.symbols,
                &def_paths,
            )
            .expect("foreign module definition path");
            let zebra_id = intern_module_def_path(
                package,
                &[api, zebra],
                &consumer.packages,
                &consumer.symbols,
                &def_paths,
            )
            .expect("foreign module definition path");
            let api_path = [DisambiguatedDefPathData {
                data: DefPathData::Module(api),
                disambiguator: 0,
            }];
            let public_name = consumer
                .symbols
                .intern("Public")
                .expect("member name interns");
            let private_name = consumer
                .symbols
                .intern("Hidden")
                .expect("member name interns");
            let exported_name = consumer
                .symbols
                .intern("exported")
                .expect("member name interns");
            let forwarded_name = consumer
                .symbols
                .intern("Forwarded")
                .expect("member name interns");
            let codec_name = consumer
                .symbols
                .intern("codec")
                .expect("interface name interns");
            let terminal_input_name = consumer
                .symbols
                .intern("terminal_input")
                .expect("interface name interns");
            let entry_name = consumer
                .symbols
                .intern("Entry")
                .expect("interface member name interns");
            let run_name = consumer
                .symbols
                .intern("run")
                .expect("interface member name interns");
            let public_res = Res::Def(
                DefKind::Struct,
                intern_path(
                    package,
                    &api_path,
                    DefPathData::TypeNs(public_name),
                    0,
                    &consumer.packages,
                    &consumer.symbols,
                    &def_paths,
                )
                .expect("foreign public item path")
                .to_def_id(),
            );
            let private_res = Res::Def(
                DefKind::Struct,
                intern_path(
                    package,
                    &api_path,
                    DefPathData::TypeNs(private_name),
                    0,
                    &consumer.packages,
                    &consumer.symbols,
                    &def_paths,
                )
                .expect("foreign private item path")
                .to_def_id(),
            );
            let exported_res = Res::Def(
                DefKind::Fn,
                intern_path(
                    package,
                    &api_path,
                    DefPathData::ValueNs(exported_name),
                    0,
                    &consumer.packages,
                    &consumer.symbols,
                    &def_paths,
                )
                .expect("foreign exported item path")
                .to_def_id(),
            );
            let interface_res = Res::Def(
                DefKind::Interface,
                intern_path(
                    package,
                    &api_path,
                    DefPathData::Interface(codec_name),
                    0,
                    &consumer.packages,
                    &consumer.symbols,
                    &def_paths,
                )
                .expect("foreign interface path")
                .to_def_id(),
            );
            let root_codec_res = Res::Def(
                DefKind::Interface,
                intern_path(
                    package,
                    &[],
                    DefPathData::Interface(codec_name),
                    0,
                    &consumer.packages,
                    &consumer.symbols,
                    &def_paths,
                )
                .expect("foreign root interface path")
                .to_def_id(),
            );
            let terminal_input_res = Res::Def(
                DefKind::Interface,
                intern_path(
                    package,
                    &api_path,
                    DefPathData::Interface(terminal_input_name),
                    0,
                    &consumer.packages,
                    &consumer.symbols,
                    &def_paths,
                )
                .expect("foreign kebab interface path")
                .to_def_id(),
            );
            let dummy_span = Span::new(FileId::new(901), TextRange::empty(TextSize::new(0)));
            let binding = |res, visibility, origin| Binding {
                res,
                name_span: dummy_span,
                origin,
                visibility,
            };

            let root_module = ModuleData {
                path: Vec::new(),
                file: FileId::new(901),
                parent_dir: None,
                children: BTreeMap::from([(
                    "api".to_owned(),
                    ChildEntry::Module(ModuleId::from_raw(1)),
                )]),
            };
            let api_module = ModuleData {
                path: vec![api],
                file: FileId::new(902),
                parent_dir: Some(ModuleId::ROOT),
                children: BTreeMap::from([
                    (
                        "alpha".to_owned(),
                        ChildEntry::Module(ModuleId::from_raw(2)),
                    ),
                    (
                        "zebra".to_owned(),
                        ChildEntry::Module(ModuleId::from_raw(3)),
                    ),
                ]),
            };
            let alpha_module = ModuleData {
                path: vec![api, alpha],
                file: FileId::new(903),
                parent_dir: Some(ModuleId::from_raw(1)),
                children: BTreeMap::new(),
            };
            let zebra_module = ModuleData {
                path: vec![api, zebra],
                file: FileId::new(904),
                parent_dir: Some(ModuleId::from_raw(1)),
                children: BTreeMap::new(),
            };
            let tree = ModuleTree {
                package,
                modules: vec![root_module, api_module, alpha_module, zebra_module],
                namespaces: Vec::new(),
                diagnostics: Vec::new(),
            };
            let mut module_scopes = [root_id, api_id, alpha_id, zebra_id]
                .into_iter()
                .map(|module_def_id| Phase1ModuleScopes {
                    module_def_id,
                    declared: HashMap::new(),
                    members: HashMap::new(),
                    deferred_source_members: HashMap::new(),
                    withheld_public_imports: HashSet::new(),
                    scope: HashMap::new(),
                    imports: Vec::new(),
                })
                .collect::<Vec<_>>();
            let root_scope = &mut module_scopes[ModuleId::ROOT.raw() as usize];
            root_scope.declared.insert(
                codec_name,
                binding(root_codec_res, Visibility::Pub, BindingOrigin::Decl),
            );
            root_scope.members = root_scope.declared.clone();
            let api_scope = &mut module_scopes[1];
            api_scope.declared.insert(
                public_name,
                binding(public_res, Visibility::Pub, BindingOrigin::Decl),
            );
            api_scope.declared.insert(
                private_name,
                binding(private_res, Visibility::Private, BindingOrigin::Decl),
            );
            api_scope.declared.insert(
                exported_name,
                binding(exported_res, Visibility::Export, BindingOrigin::Decl),
            );
            api_scope.declared.insert(
                codec_name,
                binding(interface_res, Visibility::Pub, BindingOrigin::Decl),
            );
            api_scope.declared.insert(
                terminal_input_name,
                binding(terminal_input_res, Visibility::Pub, BindingOrigin::Decl),
            );
            api_scope.members = api_scope.declared.clone();
            api_scope.members.insert(
                forwarded_name,
                binding(
                    public_res,
                    Visibility::Pub,
                    BindingOrigin::PubUse {
                        import: ImportIndex(0),
                    },
                ),
            );
            let Res::Def(DefKind::Interface, codec_def_id) = interface_res else {
                unreachable!("foreign interface binding has interface resolution")
            };
            let Res::Def(DefKind::Interface, root_codec_def_id) = root_codec_res else {
                unreachable!("foreign root interface binding has interface resolution")
            };
            let Res::Def(DefKind::Interface, terminal_input_def_id) = terminal_input_res else {
                unreachable!("foreign kebab interface binding has interface resolution")
            };
            let source_interface_scope = |interface_name: Symbol| {
                let interface_path = [
                    DisambiguatedDefPathData {
                        data: DefPathData::Module(api),
                        disambiguator: 0,
                    },
                    DisambiguatedDefPathData {
                        data: DefPathData::Interface(interface_name),
                        disambiguator: 0,
                    },
                ];
                let entry_res = Res::Def(
                    DefKind::Struct,
                    intern_path(
                        package,
                        &interface_path,
                        DefPathData::TypeNs(entry_name),
                        0,
                        &consumer.packages,
                        &consumer.symbols,
                        &def_paths,
                    )
                    .expect("foreign interface member path")
                    .to_def_id(),
                );
                let run_res = Res::Def(
                    DefKind::Fn,
                    intern_path(
                        package,
                        &interface_path,
                        DefPathData::ValueNs(run_name),
                        0,
                        &consumer.packages,
                        &consumer.symbols,
                        &def_paths,
                    )
                    .expect("foreign interface function path")
                    .to_def_id(),
                );
                InterfaceScope {
                    members: HashMap::from([
                        (
                            entry_name,
                            binding(entry_res, Visibility::Pub, BindingOrigin::Decl),
                        ),
                        (
                            run_name,
                            binding(run_res, Visibility::Pub, BindingOrigin::Decl),
                        ),
                    ]),
                }
            };
            let mut interface_scopes = HashMap::from([(
                root_codec_def_id,
                InterfaceScope {
                    members: HashMap::new(),
                },
            )]);
            interface_scopes.insert(codec_def_id, source_interface_scope(codec_name));
            interface_scopes.insert(
                terminal_input_def_id,
                source_interface_scope(terminal_input_name),
            );
            let scopes = Phase1PackageScopes {
                modules: module_scopes,
                interfaces: interface_scopes,
                exports: BTreeMap::new(),
                top_level_owners: Vec::new(),
                function_owners: Vec::new(),
                invariant_owners: Vec::new(),
                refinement_predicate_owners: Vec::new(),
                extern_function_owners: Vec::new(),
                diagnostics: Vec::new(),
            };
            Self {
                visible_identity: "acme:foreign".to_owned(),
                tree,
                scopes,
                codec_def_id,
                root_codec_def_id,
                terminal_input_def_id,
                def_paths,
            }
        }

        fn scope(&self) -> ForeignPackageScope<'_> {
            ForeignPackageScope {
                visible_identity: &self.visible_identity,
                module_tree: &self.tree,
                scopes: &self.scopes,
            }
        }
    }

    impl Fixture {
        fn new(text: &str, target: &str) -> Self {
            Self::new_with_identity(text, target, "acme:phase1#0.1")
        }

        fn new_with_identity(text: &str, target: &str, identity: &str) -> Self {
            Self::new_with_parse_recovery(text, target, identity, false)
        }

        fn new_with_parse_recovery(
            text: &str,
            target: &str,
            identity: &str,
            allow_parse_errors: bool,
        ) -> Self {
            let package_interner = PackageInterner::new();
            let package = package_interner
                .intern(identity)
                .expect("package identity interns");
            let file = FileId::new(41);
            let source = SourceFile::new(file, text, false).expect("source is valid");
            let snapshot = WorkspaceSnapshot::new([SnapshotFile::new(
                Arc::new(source.clone()),
                "src/lib.sai",
                None,
                None,
            )])
            .expect("snapshot is valid");
            let parsed = sai_syntax::parse(&snapshot, file).expect("source parses");
            if !allow_parse_errors {
                assert!(
                    parsed.errors.is_empty(),
                    "parse errors: {:?}",
                    parsed.errors
                );
            }
            let ast_ids = ast::AstIdMap::new(file, &parsed.root).expect("AST IDs bind");
            let symbols = Interner::new();
            let target_cfg =
                TargetCfg::new(target, std::iter::empty::<&str>()).expect("target is valid");
            let filtered = ItemTree::collect_for_target(
                file,
                text,
                &parsed.root,
                &ast_ids,
                &symbols,
                &snapshot,
                &target_cfg,
            )
            .expect("item tree collects and target-filters");
            Self {
                package,
                packages: package_interner,
                symbols,
                file,
                snapshot,
                source,
                parsed,
                ast_ids,
                filtered,
                target_cfg,
            }
        }

        fn collect(&self) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_context(Phase1BuildContext::default())
        }

        fn collect_with_context(
            &self,
            build_context: Phase1BuildContext,
        ) -> (Phase1PackageScopes, DefPathInterner) {
            let tree = ModuleTree {
                package: self.package,
                modules: vec![ModuleData {
                    path: Vec::new(),
                    file: self.file,
                    parent_dir: None,
                    children: BTreeMap::new(),
                }],
                namespaces: Vec::new(),
                diagnostics: Vec::new(),
            };
            let paths = DefPathInterner::new(self.package, &self.packages, &self.symbols)
                .expect("definition path interner");
            let inputs = BTreeMap::from([(
                super::super::ModuleId::ROOT,
                FilteredModule {
                    filtered: &self.filtered,
                    ast_ids: &self.ast_ids,
                    root: &self.parsed.root,
                    source: &self.source,
                    source_ref: SourceRef {
                        path: "src/lib.sai".to_owned(),
                        package: None,
                        snapshot: None,
                    },
                },
            )]);
            let result = collect_phase1(
                &tree,
                &inputs,
                Phase1CollectionConfig {
                    snapshot: &self.snapshot,
                    target_cfg: &self.target_cfg,
                    build_context,
                },
                &self.packages,
                &self.symbols,
                &paths,
            )
            .expect("Phase 1 collection");
            (result, paths)
        }

        fn collect_with_local_modules(
            &self,
            module_sources: &[(&str, &str)],
        ) -> Phase1PackageScopes {
            self.collect_with_local_modules_and_paths(module_sources).0
        }

        fn collect_with_local_modules_and_paths(
            &self,
            module_sources: &[(&str, &str)],
        ) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_local_modules_and_paths_and_requirements(module_sources, &[], false)
        }

        fn collect_with_local_modules_and_paths_and_requirements(
            &self,
            module_sources: &[(&str, &str)],
            requirements: &[PackageUseRequirement],
            analyzes_tests: bool,
        ) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_local_modules_and_paths_and_requirements_for_package(
                module_sources,
                requirements,
                analyzes_tests,
                true,
            )
        }

        fn collect_with_local_modules_and_paths_and_requirements_for_package(
            &self,
            module_sources: &[(&str, &str)],
            requirements: &[PackageUseRequirement],
            analyzes_tests: bool,
            is_root_package: bool,
        ) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_local_modules_and_paths_and_optional_requirements_for_package(
                module_sources,
                Some(requirements),
                analyzes_tests,
                is_root_package,
            )
        }

        fn collect_with_local_modules_and_paths_and_optional_requirements_for_package(
            &self,
            module_sources: &[(&str, &str)],
            requirements: Option<&[PackageUseRequirement]>,
            analyzes_tests: bool,
            is_root_package: bool,
        ) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_scopes(
                module_sources,
                requirements,
                analyzes_tests,
                is_root_package,
                &[],
            )
        }

        fn collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_scopes(
            &self,
            module_sources: &[(&str, &str)],
            requirements: Option<&[PackageUseRequirement]>,
            analyzes_tests: bool,
            is_root_package: bool,
            foreign_scopes: &[ForeignPackageScope<'_>],
        ) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                module_sources,
                requirements,
                analyzes_tests,
                is_root_package,
                foreign_scopes,
                &[],
            )
        }

        fn collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
            &self,
            module_sources: &[(&str, &str)],
            requirements: Option<&[PackageUseRequirement]>,
            analyzes_tests: bool,
            is_root_package: bool,
            foreign_scopes: &[ForeignPackageScope<'_>],
            foreign_wit_views: &[ForeignWitViewScope<'_>],
        ) -> (Phase1PackageScopes, DefPathInterner) {
            self.collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                module_sources,
                requirements,
                analyzes_tests,
                is_root_package,
                foreign_scopes,
                foreign_wit_views,
                &[],
                &[],
            )
        }

        fn collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
            &self,
            module_sources: &[(&str, &str)],
            requirements: Option<&[PackageUseRequirement]>,
            analyzes_tests: bool,
            is_root_package: bool,
            foreign_scopes: &[ForeignPackageScope<'_>],
            foreign_wit_views: &[ForeignWitViewScope<'_>],
            unavailable_wit_identities: &[String],
            foreign_source_member_scopes: &[ForeignSourceMemberScope<'_>],
        ) -> (Phase1PackageScopes, DefPathInterner) {
            struct ExtraInput {
                module_name: Symbol,
                file: FileId,
                path: String,
                source: SourceFile,
                parsed: Parse,
                ast_ids: ast::AstIdMap,
                filtered: TargetFilterResult,
            }

            let mut sources = vec![(self.file, "src/lib.sai".to_owned(), self.source.clone())];
            let mut extras = Vec::new();
            for (index, (module_name, text)) in module_sources.iter().enumerate() {
                let file = FileId::new(42 + index as u32);
                let path = format!("src/{module_name}.sai");
                let source = SourceFile::new(file, *text, false).expect("source is valid");
                let symbol = self
                    .symbols
                    .intern(module_name)
                    .expect("module name interns");
                sources.push((file, path.clone(), source.clone()));
                extras.push((symbol, file, path, source, *text));
            }
            let snapshot = WorkspaceSnapshot::new(sources.iter().map(|(_, path, source)| {
                SnapshotFile::new(Arc::new(source.clone()), path, None, None)
            }))
            .expect("package snapshot is valid");

            let mut extra_inputs = Vec::new();
            for (module_name, file, path, source, text) in extras {
                let parsed = sai_syntax::parse(&snapshot, file).expect("source parses");
                assert!(
                    parsed.errors.is_empty(),
                    "parse errors: {:?}",
                    parsed.errors
                );
                let ast_ids = ast::AstIdMap::new(file, &parsed.root).expect("AST IDs bind");
                let filtered = ItemTree::collect_for_target(
                    file,
                    text,
                    &parsed.root,
                    &ast_ids,
                    &self.symbols,
                    &snapshot,
                    &self.target_cfg,
                )
                .expect("item tree collects and target-filters");
                extra_inputs.push(ExtraInput {
                    module_name,
                    file,
                    path,
                    source,
                    parsed,
                    ast_ids,
                    filtered,
                });
            }

            let mut root_children = BTreeMap::new();
            let mut modules = vec![ModuleData {
                path: Vec::new(),
                file: self.file,
                parent_dir: None,
                children: BTreeMap::new(),
            }];
            for (index, extra) in extra_inputs.iter().enumerate() {
                let id = ModuleId::from_raw((index + 1) as u32);
                let name = self
                    .symbols
                    .resolve(extra.module_name)
                    .expect("module name resolves")
                    .to_string();
                root_children.insert(name, ChildEntry::Module(id));
                modules.push(ModuleData {
                    path: vec![extra.module_name],
                    file: extra.file,
                    parent_dir: Some(ModuleId::ROOT),
                    children: BTreeMap::new(),
                });
            }
            modules[0].children = root_children;
            let tree = ModuleTree {
                package: self.package,
                modules,
                namespaces: Vec::new(),
                diagnostics: Vec::new(),
            };
            let root_input = FilteredModule {
                filtered: &self.filtered,
                ast_ids: &self.ast_ids,
                root: &self.parsed.root,
                source: &self.source,
                source_ref: SourceRef {
                    path: "src/lib.sai".to_owned(),
                    package: None,
                    snapshot: None,
                },
            };
            let mut inputs = BTreeMap::from([(ModuleId::ROOT, root_input)]);
            for (index, extra) in extra_inputs.iter().enumerate() {
                let module_id = ModuleId::from_raw((index + 1) as u32);
                inputs.insert(
                    module_id,
                    FilteredModule {
                        filtered: &extra.filtered,
                        ast_ids: &extra.ast_ids,
                        root: &extra.parsed.root,
                        source: &extra.source,
                        source_ref: SourceRef {
                            path: extra.path.clone(),
                            package: None,
                            snapshot: None,
                        },
                    },
                );
            }
            let paths = DefPathInterner::new(self.package, &self.packages, &self.symbols)
                .expect("definition path interner");
            let mut scopes = collect_phase1(
                &tree,
                &inputs,
                Phase1CollectionConfig {
                    snapshot: &snapshot,
                    target_cfg: &self.target_cfg,
                    build_context: Phase1BuildContext {
                        is_root_package,
                        ..Phase1BuildContext::default()
                    },
                },
                &self.packages,
                &self.symbols,
                &paths,
            )
            .expect("Phase 1 collection");
            scopes.diagnostics.extend(
                crate::use_target_diagnostics::collect_local_use_target_diagnostics(
                    &tree,
                    &inputs,
                    &scopes,
                    &self.packages,
                    &self.symbols,
                )
                .expect("local use targets collect"),
            );
            let local_import_diagnostics =
                collect_module_alias_bindings_with_foreign_wit_views_unavailable_and_source_scopes(
                    &tree,
                    &inputs,
                    &mut scopes,
                    &self.packages,
                    &self.symbols,
                    &paths,
                    requirements,
                    &self.target_cfg,
                    analyzes_tests,
                    is_root_package,
                    foreign_scopes,
                    foreign_wit_views,
                    unavailable_wit_identities,
                    foreign_source_member_scopes,
                )
                .expect("local and foreign use items collect");
            scopes.diagnostics.extend(local_import_diagnostics);
            (scopes, paths)
        }
    }

    fn text<'a>(symbols: &'a Interner, symbol: Symbol) -> String {
        symbols.resolve(symbol).unwrap().to_string()
    }

    fn wasi_view(fixture: &Fixture, package_name: &str) -> WitView {
        let package = fixture
            .symbols
            .intern(package_name)
            .expect("WASI package name");
        let unit = WitUnit::wasi(
            package,
            &fixture.symbols,
            &Version::parse("0.2.3").expect("WASI version"),
        )
        .expect("embedded WASI unit");
        let model = load_embedded_wasi_package(&unit, &fixture.symbols)
            .expect("embedded WASI package loads")
            .root()
            .clone();
        let view_package = fixture
            .packages
            .intern(unit.stable_key())
            .expect("WIT view package interns");
        let paths = Arc::new(
            DefPathInterner::new(view_package, &fixture.packages, &fixture.symbols)
                .expect("WIT view interner"),
        );
        WitView::build(model, &fixture.packages, &fixture.symbols, paths).expect("WIT view builds")
    }

    fn wit_view_with_interfaces(fixture: &Fixture, names: &[&str]) -> WitView {
        let package = fixture
            .packages
            .intern("acme:foreign#1")
            .expect("WIT package interns");
        let version = Version::parse("1.0.0").expect("WIT package version parses");
        let selected = MvsPackageVersion::new("acme:foreign", version.clone())
            .expect("selected WIT package version");
        let unit =
            WitUnit::dir(package, &fixture.packages, &selected).expect("directory WIT unit builds");
        let mut interfaces = WitIndexVec::new();
        for name in names {
            interfaces
                .push(WitInterface {
                    name: (*name).to_owned(),
                    docs: None,
                    since: None,
                    deprecated: None,
                    items: WitIndexVec::new(),
                    span: None,
                })
                .expect("WIT interface appends");
        }
        let model = WitPackage {
            unit: unit.clone(),
            name: WitPackageName {
                namespace: "acme".to_owned(),
                name: "foreign".to_owned(),
                version: Some(version),
            },
            interfaces,
            worlds: WitIndexVec::new(),
            declaration_order: Vec::new(),
        };
        let view_package = fixture
            .packages
            .intern(unit.stable_key())
            .expect("WIT view package interns");
        let paths = Arc::new(
            DefPathInterner::new(view_package, &fixture.packages, &fixture.symbols)
                .expect("WIT view interner"),
        );
        WitView::build(model, &fixture.packages, &fixture.symbols, paths).expect("WIT view builds")
    }

    fn generated_test_view(
        fixture: &Fixture,
        source_def_paths: &DefPathInterner,
        interface_name: &str,
        origin: DefId,
    ) -> WitView {
        generated_test_view_with_world(fixture, source_def_paths, interface_name, origin, &[])
    }

    fn generated_test_view_with_world(
        fixture: &Fixture,
        source_def_paths: &DefPathInterner,
        interface_name: &str,
        origin: DefId,
        world_names: &[&str],
    ) -> WitView {
        generated_test_view_for_package(
            fixture,
            source_def_paths,
            "acme:foreign",
            interface_name,
            origin,
            world_names,
        )
    }

    fn generated_test_view_for_package(
        fixture: &Fixture,
        source_def_paths: &DefPathInterner,
        package_identity: &str,
        interface_name: &str,
        origin: DefId,
        world_names: &[&str],
    ) -> WitView {
        let package = source_def_paths.package();
        let selected = MvsPackageVersion::new(
            package_identity,
            Version::parse("1.0.0").expect("generated package version"),
        )
        .expect("selected package version");
        let unit =
            WitUnit::generated(package, &fixture.packages, &selected).expect("generated WIT unit");
        let mut items = WitIndexVec::new();
        items
            .push(WitItem {
                name: "entry".to_owned(),
                docs: None,
                since: None,
                deprecated: None,
                kind: WitItemKind::Record(Vec::new()),
                unsupported: None,
                declaration_span: None,
                declaration_token_pairs: None,
                span: None,
            })
            .expect("WIT item appends");
        items
            .push(WitItem {
                name: "run".to_owned(),
                docs: None,
                since: None,
                deprecated: None,
                kind: WitItemKind::Func(sai_wit::WitFunc {
                    params: Vec::new(),
                    result: None,
                    is_async: false,
                }),
                unsupported: None,
                declaration_span: None,
                declaration_token_pairs: None,
                span: None,
            })
            .expect("WIT item appends");
        let mut interfaces = WitIndexVec::new();
        interfaces
            .push(WitInterface {
                name: interface_name.to_owned(),
                docs: None,
                since: None,
                deprecated: None,
                items,
                span: None,
            })
            .expect("WIT interface appends");
        let mut worlds = WitIndexVec::new();
        for world_name in world_names {
            worlds
                .push(WitWorld {
                    name: (*world_name).to_owned(),
                    docs: None,
                    since: None,
                    deprecated: None,
                    imports: Vec::new(),
                    exports: Vec::new(),
                    includes: Vec::new(),
                    source_order: Vec::new(),
                    unsupported: None,
                    span: None,
                })
                .expect("WIT world appends");
        }
        let (namespace, name) = package_identity
            .split_once(':')
            .expect("WIT package has a namespace");
        let model = WitPackage {
            unit: unit.clone(),
            name: WitPackageName {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
                version: Some(Version::parse("1.0.0").expect("generated package version")),
            },
            interfaces,
            worlds,
            declaration_order: Vec::new(),
        };
        let view_package = fixture
            .packages
            .intern(unit.stable_key())
            .expect("generated view package interns");
        let view_paths = Arc::new(
            DefPathInterner::new(view_package, &fixture.packages, &fixture.symbols)
                .expect("generated view interner"),
        );
        WitView::build_with_origins(
            model,
            &fixture.packages,
            &fixture.symbols,
            view_paths,
            source_def_paths,
            &[(interface_name.to_owned(), origin)],
        )
        .expect("generated view builds")
    }

    #[test]
    fn generated_wit_kebab_path_resolves_source_interface_by_origin() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api/terminal-input\n",
                "use acme:foreign/api/terminal-input.{Entry as Imported}\n",
                "use acme:foreign/api.{terminal_input as ImportedInterface}\n",
                "use acme:foreign/api/terminal_input_alias\n",
            ),
            "wasm32-core",
        );
        let mut foreign = ForeignScopeFixture::new(&fixture);
        let terminal_input_alias = fixture.symbols.intern("terminal_input_alias").unwrap();
        let terminal_input = fixture.symbols.intern("terminal_input").unwrap();
        let alias_binding = foreign.scopes.modules[1].members[&terminal_input].clone();
        foreign.scopes.modules[1]
            .members
            .insert(terminal_input_alias, alias_binding);
        let view = generated_test_view(
            &fixture,
            &foreign.def_paths,
            "terminal-input",
            foreign.terminal_input_def_id,
        );
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let terminal_input = fixture.symbols.intern("terminal_input").unwrap();
        let imported = fixture.symbols.intern("Imported").unwrap();
        let imported_interface = fixture.symbols.intern("ImportedInterface").unwrap();
        let reexported_interface = fixture.symbols.intern("terminal_input_alias").unwrap();
        let interface = &view.interfaces["terminal-input"];
        assert_eq!(
            root.scope[&terminal_input].res,
            Res::Def(DefKind::Interface, interface.def),
            "the kebab WIT path binds the generated interface's SAI name"
        );
        assert_eq!(
            root.scope[&imported].res,
            Res::Def(DefKind::Struct, interface.members["Entry"].def),
            "the item list resolves through the generated view"
        );
        assert_eq!(
            root.scope[&imported_interface].res,
            Res::Def(DefKind::Interface, interface.def),
            "an item list from the source module replaces its source interface with the generated view"
        );
        assert_eq!(
            root.scope[&reexported_interface].res,
            Res::Def(DefKind::Interface, interface.def),
            "qualified lookup sees public interface aliases stored in the finalized member scope"
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::UnknownModule
                    | Code::FeatureNotImplemented
                    | Code::PrivateItem
                    | Code::UnresolvedImport
            )
        }));
    }

    #[test]
    fn transitive_source_interface_reexports_use_the_owning_generated_view() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api.{remote_codec as Imported}\n",
                "use acme:foreign/api/remote_codec\n",
                "use acme:foreign/api/terminal-input as local_interface\n",
            ),
            "wasm32-core",
        );
        let mut foreign = ForeignScopeFixture::new(&fixture);
        let origin_package = fixture
            .packages
            .intern("acme:origin#1")
            .expect("transitive source package interns");
        let origin_def_paths =
            DefPathInterner::new(origin_package, &fixture.packages, &fixture.symbols)
                .expect("transitive definition path interner");
        let api = fixture.symbols.intern("api").unwrap();
        let shared = fixture.symbols.intern("shared").unwrap();
        let source_interface = intern_path(
            origin_package,
            &[DisambiguatedDefPathData {
                data: DefPathData::Module(api),
                disambiguator: 0,
            }],
            DefPathData::Interface(shared),
            0,
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("transitive source interface path")
        .to_def_id();
        let reexported_name = fixture.symbols.intern("remote_codec").unwrap();
        let mut reexported_binding =
            foreign.scopes.modules[1].members[&fixture.symbols.intern("codec").unwrap()].clone();
        reexported_binding.res = Res::Def(DefKind::Interface, source_interface);
        foreign.scopes.modules[1]
            .members
            .insert(reexported_name, reexported_binding);

        let direct_view = generated_test_view(
            &fixture,
            &foreign.def_paths,
            "terminal-input",
            foreign.terminal_input_def_id,
        );
        let origin_view = generated_test_view_for_package(
            &fixture,
            &origin_def_paths,
            "acme:origin",
            "shared",
            source_interface,
            &[],
        );
        let wit_scopes = [
            ForeignWitViewScope {
                visible_identity: "acme:foreign",
                view: &direct_view,
                source_def_paths: Some(&foreign.def_paths),
                directly_visible: true,
            },
            ForeignWitViewScope {
                visible_identity: "acme:origin",
                view: &origin_view,
                source_def_paths: Some(&origin_def_paths),
                directly_visible: false,
            },
        ];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let imported = fixture.symbols.intern("Imported").unwrap();
        let qualified = fixture.symbols.intern("remote_codec").unwrap();
        let local_interface = fixture.symbols.intern("local_interface").unwrap();
        let expected = Res::Def(DefKind::Interface, origin_view.interfaces["shared"].def);
        assert_eq!(root.scope[&imported].res, expected);
        assert_eq!(root.scope[&qualified].res, expected);
        assert_eq!(
            root.scope[&local_interface].res,
            Res::Def(
                DefKind::Interface,
                direct_view.interfaces["terminal-input"].def
            ),
            "the direct interface remains resolvable beside an unrelated transitive re-export"
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                !matches!(
                    diagnostic.code,
                    Code::UnresolvedImport | Code::UnknownModule | Code::FeatureNotImplemented
                )
            }),
            "the transitive interface resolves through its owning Generated view"
        );

        let (source_only_scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
            );
        assert_eq!(
            source_only_scopes.modules[ModuleId::ROOT.raw() as usize].scope[&imported].res,
            Res::Def(DefKind::Interface, source_interface),
            "the source-only compatibility entrypoint keeps its historical re-export binding when no WIT closure was supplied"
        );
    }

    #[test]
    fn transitive_generated_view_without_origins_still_owns_its_source_package() {
        let fixture = Fixture::new(
            "use acme:foreign/api/remote_codec as omitted\n",
            "wasm32-core",
        );
        let mut foreign = ForeignScopeFixture::new(&fixture);
        let origin_package = fixture
            .packages
            .intern("acme:origin#1")
            .expect("transitive source package interns");
        let origin_def_paths =
            DefPathInterner::new(origin_package, &fixture.packages, &fixture.symbols)
                .expect("transitive definition path interner");
        let api = fixture.symbols.intern("api").unwrap();
        let shared = fixture.symbols.intern("shared").unwrap();
        let source_interface = intern_path(
            origin_package,
            &[DisambiguatedDefPathData {
                data: DefPathData::Module(api),
                disambiguator: 0,
            }],
            DefPathData::Interface(shared),
            0,
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("transitive source interface path")
        .to_def_id();
        let remote_codec = fixture.symbols.intern("remote_codec").unwrap();
        let mut reexported_binding =
            foreign.scopes.modules[1].members[&fixture.symbols.intern("codec").unwrap()].clone();
        reexported_binding.res = Res::Def(DefKind::Interface, source_interface);
        foreign.scopes.modules[1]
            .members
            .insert(remote_codec, reexported_binding);

        let direct_view =
            generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let mut transitive_view = generated_test_view_for_package(
            &fixture,
            &origin_def_paths,
            "acme:origin",
            "shared",
            source_interface,
            &[],
        );
        for interface in transitive_view.interfaces.values_mut() {
            interface.origin = None;
            interface.origin_identity = None;
        }
        let wit_scopes = [
            ForeignWitViewScope {
                visible_identity: "acme:foreign",
                view: &direct_view,
                source_def_paths: Some(&foreign.def_paths),
                directly_visible: true,
            },
            ForeignWitViewScope {
                visible_identity: "acme:origin",
                view: &transitive_view,
                source_def_paths: None,
                directly_visible: false,
            },
        ];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let omitted = fixture.symbols.intern("omitted").unwrap();
        assert_eq!(
            root.scope[&omitted].res,
            Res::Err,
            "the transitive Generated view is selected by its owner package even without origins"
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                diagnostic.code != Code::UnknownModule
                    && diagnostic.code != Code::FeatureNotImplemented
            }),
            "the owning Generated view determines omission without a misleading source-path error"
        );
    }

    #[test]
    fn partial_transitive_view_without_requested_interface_defers_reexport() {
        let fixture = Fixture::new(
            "use acme:foreign/api/remote_codec as deferred\n",
            "wasm32-core",
        );
        let mut foreign = ForeignScopeFixture::new(&fixture);
        let origin_package = fixture
            .packages
            .intern("acme:origin#1")
            .expect("transitive source package interns");
        let origin_def_paths =
            DefPathInterner::new(origin_package, &fixture.packages, &fixture.symbols)
                .expect("transitive definition path interner");
        let api = fixture.symbols.intern("api").unwrap();
        let shared = fixture.symbols.intern("shared").unwrap();
        let unrelated = fixture.symbols.intern("unrelated").unwrap();
        let source_interface = intern_path(
            origin_package,
            &[DisambiguatedDefPathData {
                data: DefPathData::Module(api),
                disambiguator: 0,
            }],
            DefPathData::Interface(shared),
            0,
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("transitive source interface path")
        .to_def_id();
        let unrelated_interface = intern_path(
            origin_package,
            &[],
            DefPathData::Interface(unrelated),
            0,
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("unrelated source interface path")
        .to_def_id();
        let remote_codec = fixture.symbols.intern("remote_codec").unwrap();
        let mut reexported_binding =
            foreign.scopes.modules[1].members[&fixture.symbols.intern("codec").unwrap()].clone();
        reexported_binding.res = Res::Def(DefKind::Interface, source_interface);
        foreign.scopes.modules[1]
            .members
            .insert(remote_codec, reexported_binding);

        let direct_view =
            generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let mut partial_view = generated_test_view_for_package(
            &fixture,
            &origin_def_paths,
            "acme:origin",
            "unrelated",
            unrelated_interface,
            &[],
        );
        partial_view.complete = false;
        assert!(
            partial_view.interfaces["unrelated"].origin.is_some(),
            "the partial view contains an unrelated source origin"
        );
        let wit_scopes = [
            ForeignWitViewScope {
                visible_identity: "acme:foreign",
                view: &direct_view,
                source_def_paths: Some(&foreign.def_paths),
                directly_visible: true,
            },
            ForeignWitViewScope {
                visible_identity: "acme:origin",
                view: &partial_view,
                source_def_paths: Some(&origin_def_paths),
                directly_visible: false,
            },
        ];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let deferred = fixture.symbols.intern("deferred").unwrap();
        assert!(
            !root.scope.contains_key(&deferred),
            "a partial view cannot prove that the requested source interface was omitted"
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                !matches!(
                    diagnostic.code,
                    Code::UnresolvedImport | Code::UnknownModule | Code::FeatureNotImplemented
                )
            }),
            "the missing generated interface stays deferred without a secondary diagnostic"
        );
    }

    #[test]
    fn transitive_omitted_member_uses_its_owner_source_scope() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api/remote_codec.{run as omitted_run}\n",
                "use acme:foreign/api/remote_codec.{NotThere}\n",
            ),
            "wasm32-core",
        );
        let mut foreign = ForeignScopeFixture::new(&fixture);
        let origin_package = fixture
            .packages
            .intern("acme:origin#1")
            .expect("transitive source package interns");
        let origin_def_paths =
            DefPathInterner::new(origin_package, &fixture.packages, &fixture.symbols)
                .expect("transitive definition path interner");
        let shared = fixture.symbols.intern("shared").unwrap();
        let run = fixture.symbols.intern("run").unwrap();
        let source_interface = intern_path(
            origin_package,
            &[],
            DefPathData::Interface(shared),
            0,
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("transitive source interface path")
        .to_def_id();
        let source_run = intern_path(
            origin_package,
            &[DisambiguatedDefPathData {
                data: DefPathData::Interface(shared),
                disambiguator: 0,
            }],
            DefPathData::ValueNs(run),
            0,
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("transitive source item path")
        .to_def_id();
        let remote_codec = fixture.symbols.intern("remote_codec").unwrap();
        let mut reexported_binding =
            foreign.scopes.modules[1].members[&fixture.symbols.intern("codec").unwrap()].clone();
        reexported_binding.res = Res::Def(DefKind::Interface, source_interface);
        foreign.scopes.modules[1]
            .members
            .insert(remote_codec, reexported_binding);

        let direct_view =
            generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let mut transitive_view = generated_test_view_for_package(
            &fixture,
            &origin_def_paths,
            "acme:origin",
            "shared",
            source_interface,
            &[],
        );
        transitive_view
            .interfaces
            .get_mut("shared")
            .unwrap()
            .members
            .remove("run")
            .expect("test omits a source member from generated WIT");
        let wit_scopes = [
            ForeignWitViewScope {
                visible_identity: "acme:foreign",
                view: &direct_view,
                source_def_paths: Some(&foreign.def_paths),
                directly_visible: true,
            },
            ForeignWitViewScope {
                visible_identity: "acme:origin",
                view: &transitive_view,
                source_def_paths: Some(&origin_def_paths),
                directly_visible: false,
            },
        ];

        let root_id = intern_module_def_path(
            origin_package,
            &[],
            &fixture.packages,
            &fixture.symbols,
            &origin_def_paths,
        )
        .expect("transitive package root path");
        let origin_tree = ModuleTree {
            package: origin_package,
            modules: vec![ModuleData {
                path: Vec::new(),
                file: FileId::new(80),
                parent_dir: None,
                children: BTreeMap::new(),
            }],
            namespaces: Vec::new(),
            diagnostics: Vec::new(),
        };
        let origin_scopes = Phase1PackageScopes {
            modules: vec![Phase1ModuleScopes {
                module_def_id: root_id,
                declared: HashMap::new(),
                members: HashMap::new(),
                deferred_source_members: HashMap::new(),
                withheld_public_imports: HashSet::new(),
                scope: HashMap::new(),
                imports: Vec::new(),
            }],
            interfaces: HashMap::from([(
                source_interface,
                InterfaceScope {
                    members: HashMap::from([(
                        run,
                        Binding {
                            res: Res::Def(DefKind::Fn, source_run),
                            name_span: foreign.scopes.interfaces[&foreign.codec_def_id].members
                                [&fixture.symbols.intern("run").unwrap()]
                                .name_span,
                            origin: BindingOrigin::Decl,
                            visibility: Visibility::Pub,
                        },
                    )]),
                },
            )]),
            exports: BTreeMap::new(),
            top_level_owners: Vec::new(),
            function_owners: Vec::new(),
            invariant_owners: Vec::new(),
            refinement_predicate_owners: Vec::new(),
            extern_function_owners: Vec::new(),
            diagnostics: Vec::new(),
        };
        let source_member_scopes = [ForeignSourceMemberScope {
            module_tree: &origin_tree,
            scopes: &origin_scopes,
        }];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
                &[],
                &source_member_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let known_omitted = fixture.symbols.intern("omitted_run").unwrap();
        assert_eq!(
            root.scope[&known_omitted].res,
            Res::Err,
            "an omitted item that exists in the transitive source interface is retained without an unresolved import"
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::UnresolvedImport)
                .count(),
            1,
            "an absent member still reports an unresolved import"
        );

        let mut partial_view = transitive_view.clone();
        partial_view.complete = false;
        let partial_wit_scopes = [
            ForeignWitViewScope {
                visible_identity: "acme:foreign",
                view: &direct_view,
                source_def_paths: Some(&foreign.def_paths),
                directly_visible: true,
            },
            ForeignWitViewScope {
                visible_identity: "acme:origin",
                view: &partial_view,
                source_def_paths: Some(&origin_def_paths),
                directly_visible: false,
            },
        ];
        let (partial_scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &partial_wit_scopes,
                &[],
                &source_member_scopes,
            );
        let partial_root = &partial_scopes.modules[ModuleId::ROOT.raw() as usize];
        assert_eq!(
            partial_root.scope[&known_omitted].res,
            Res::Err,
            "a partial WIT omission falls back to the owning source interface"
        );
        assert_eq!(
            partial_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::UnresolvedImport)
                .count(),
            1,
            "source scopes prove that the absent member is truly unknown"
        );
    }

    #[test]
    fn unavailable_generated_view_keeps_source_modules_available() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api as api_module\n",
                "use acme:foreign/api/codec as codec_alias\n",
                "use acme:foreign/api.{codec as codec_item}\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let unavailable = ["acme:foreign".to_owned()];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &[],
                &unavailable,
                &[],
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let api = fixture.symbols.intern("api_module").unwrap();
        let codec = fixture.symbols.intern("codec_alias").unwrap();
        let codec_item = fixture.symbols.intern("codec_item").unwrap();
        assert!(matches!(root.scope[&api].res, Res::Def(DefKind::Module, _)));
        assert!(
            !root.scope.contains_key(&codec),
            "source interface replacement is deferred when its Generated view failed"
        );
        assert!(
            !root.scope.contains_key(&codec_item),
            "item-list imports also defer an interface whose Generated view failed"
        );
        assert!(
            scopes.diagnostics.is_empty(),
            "an unavailable Generated producer does not turn valid source module access into a dependency error"
        );
    }

    #[test]
    fn unavailable_generated_view_keeps_public_source_reexports_out_of_import_scope() {
        let fixture = Fixture::new("pub use acme:foreign/api.{codec}\n", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let unavailable = ["acme:foreign".to_owned()];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &[],
                &unavailable,
                &[],
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let codec = fixture.symbols.intern("codec").unwrap();
        assert!(
            !root.scope.contains_key(&codec) && !root.members.contains_key(&codec),
            "the unavailable generated interface must not become an ordinary import or re-export"
        );
        let deferred = root
            .deferred_source_members
            .get(&codec)
            .expect("the validated source binding is retained for source-closure analysis");
        assert_eq!(
            deferred.res,
            Res::Def(DefKind::Interface, foreign.codec_def_id)
        );

        let root_target =
            ModuleTarget::from_res(Res::Def(DefKind::Module, root.module_def_id.to_def_id()))
                .unwrap();
        assert_eq!(
            ModuleMemberIndex::new([&scopes, &foreign.scopes]).lookup_target(
                root_target,
                codec,
                fixture.package
            ),
            ModuleMemberLookup::DeferredSource,
            "indexed source lookup retains a non-resolvable deferred marker"
        );
    }

    #[test]
    fn unavailable_generated_view_reexport_alias_conflicts_do_not_leave_a_fallback() {
        let fixture = Fixture::new(
            concat!(
                "pub use acme:foreign/api.{codec as exposed}\n",
                "pub use acme:foreign/api.{codec as exposed}\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let unavailable = ["acme:foreign".to_owned()];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &[],
                &unavailable,
                &[],
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let exposed = fixture.symbols.intern("exposed").unwrap();
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1,
            "deferred re-exports still participate in source-order conflict checks"
        );
        assert!(
            !root.deferred_source_members.contains_key(&exposed),
            "an ambiguous deferred alias is not available to diagnostic-only path traversal"
        );
    }

    #[test]
    fn normal_reexport_after_deferred_alias_conflict_does_not_leak_a_member() {
        let fixture = Fixture::new(
            concat!(
                "pub use acme:foreign/api.{codec as exposed}\n",
                "pub use acme:phase1/model.{Widget as exposed}\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let unavailable = ["acme:foreign".to_owned()];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[("model", "pub type Widget {}\n")],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &[],
                &unavailable,
                &[],
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let exposed = fixture.symbols.intern("exposed").unwrap();
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1,
            "the later normal public re-export conflicts with the deferred earlier name"
        );
        assert!(
            !root.members.contains_key(&exposed)
                && !root.deferred_source_members.contains_key(&exposed),
            "the ambiguous name is unavailable to dependent member lookup"
        );
    }

    #[test]
    fn test_only_unavailable_source_reexport_never_enters_the_sidecar() {
        let fixture = Fixture::new("pub use acme:foreign/api.{codec}\n", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: true,
        }];
        let unavailable = ["acme:foreign".to_owned()];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[],
                Some(&requirements),
                true,
                true,
                &foreign_scopes,
                &[],
                &unavailable,
                &[],
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let codec = fixture.symbols.intern("codec").unwrap();
        assert!(
            !root.deferred_source_members.contains_key(&codec),
            "test-only dependencies cannot add source fallbacks to the ordinary package closure"
        );
        assert!(
            !root.members.contains_key(&codec),
            "a test-only public use does not enter the source member namespace"
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::TestDependencyOutsideTest),
            "the existing test-dependency export diagnostic remains visible"
        );
    }

    #[test]
    fn test_only_reexport_with_available_wit_view_never_enters_member_scope() {
        let fixture = Fixture::new(
            concat!(
                "pub use acme:foreign/api.{codec as exposed}\n",
                "pub use acme:phase1/model.{Widget as exposed}\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let view = generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: true,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views_unavailable_and_source_scopes(
                &[("model", "pub type Widget {}\n")],
                Some(&requirements),
                true,
                true,
                &foreign_scopes,
                &wit_scopes,
                &[],
                &[],
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let exposed = fixture.symbols.intern("exposed").unwrap();
        assert_eq!(
            root.scope.get(&exposed).map(|binding| binding.res),
            Some(Res::Err),
            "the diagnosed public test-only import still binds its name to suppress cascades"
        );
        assert!(
            !root.members.contains_key(&exposed)
                && !root.deferred_source_members.contains_key(&exposed),
            "a later valid re-export cannot leak through a test-only alias conflict"
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1,
            "the test-only alias remains part of duplicate name checking"
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::TestDependencyOutsideTest),
            "the public test-dependency diagnostic remains visible"
        );
    }

    #[test]
    fn unavailable_test_only_public_use_conflicts_without_leaking_later_member() {
        let fixture = Fixture::new(
            concat!(
                "pub use acme:test-support.{first as exposed}\n",
                "pub use acme:phase1/model.{Widget as exposed}\n",
            ),
            "wasm32-core",
        );
        let requirements = [PackageUseRequirement {
            identity: "acme:test-support".to_owned(),
            declaration_order: 0,
            only: None,
            test: true,
        }];
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[("model", "pub type Widget {}\n")],
            &requirements,
            false,
        );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let exposed = fixture.symbols.intern("exposed").unwrap();
        assert!(matches!(root.imports[0].res, Res::TestOnly(_)));
        assert_eq!(root.imports[1].res, Res::Err);
        assert!(
            !root.members.contains_key(&exposed)
                && !root.deferred_source_members.contains_key(&exposed),
            "a later valid re-export cannot leak through an unavailable test-only alias"
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1,
            "unavailable test-only names remain part of source-order conflict checking"
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::TestDependencyOutsideTest),
            "the test dependency remains diagnosed outside test analysis"
        );
    }

    #[test]
    fn generated_wit_world_paths_precede_source_interface_fallback() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/command as world_only\n",
                "use acme:foreign/codec as interface_world_collision\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let view = generated_test_view_with_world(
            &fixture,
            &foreign.def_paths,
            "codec",
            foreign.root_codec_def_id,
            &["command", "codec"],
        );
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::InvalidUseTarget)
                .count(),
            2,
            "a world is invalid both alone and when a source interface has the same name"
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                diagnostic.code != Code::UnknownModule
                    && diagnostic.code != Code::FeatureNotImplemented
            }),
            "the generated view owns its WIT world paths before source fallback"
        );
    }

    #[test]
    fn generated_views_without_origins_do_not_require_source_path_interners() {
        let fixture = Fixture::new("use acme:foreign/api/codec as codec_alias\n", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let mut view =
            generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let interface = view.interfaces.get_mut("codec").unwrap();
        interface.origin = None;
        interface.origin_identity = None;
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: None,
            directly_visible: true,
        }];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        assert!(scopes.diagnostics.is_empty());
        let codec_alias = fixture.symbols.intern("codec_alias").unwrap();
        assert_eq!(
            scopes.modules[ModuleId::ROOT.raw() as usize].scope[&codec_alias].res,
            Res::Err,
            "a generated view without origins treats the source interface as unavailable without requiring its interner"
        );
    }

    #[test]
    fn generated_interface_lookup_rejects_same_package_wrong_source_interner() {
        let fixture = Fixture::new("", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let view = generated_test_view(
            &fixture,
            &foreign.def_paths,
            "terminal-input",
            foreign.terminal_input_def_id,
        );
        let wrong_source_def_paths = DefPathInterner::new(
            foreign.def_paths.package(),
            &fixture.packages,
            &fixture.symbols,
        )
        .expect("same-package source interner");
        let scope = ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&wrong_source_def_paths),
            directly_visible: true,
        };

        assert!(
            matches!(
                generated_origin_identity(
                    foreign.terminal_input_def_id,
                    &scope,
                    &fixture.packages,
                    &fixture.symbols
                ),
                Err(PackageScopesError::ForeignPackageScopeMismatch)
            ),
            "an interface DefId missing from a same-package interner is an invariant failure, not an omitted interface"
        );
    }

    #[test]
    fn omitted_generated_members_suppress_only_confirmed_source_items() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api/codec.{Entry as Omitted}\n",
                "pub use acme:foreign/api/codec.{Entry as Reexported}\n",
                "pub use acme:foreign/api/codec.{run as PrivateReexported}\n",
                "use acme:foreign/api/codec.{NotThere as Unknown}\n",
            ),
            "wasm32-core",
        );
        let mut foreign = ForeignScopeFixture::new(&fixture);
        let run = fixture.symbols.intern("run").unwrap();
        foreign
            .scopes
            .interfaces
            .get_mut(&foreign.codec_def_id)
            .unwrap()
            .members
            .get_mut(&run)
            .unwrap()
            .visibility = Visibility::Private;
        let view = generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let mut view = view;
        let members = &mut view.interfaces.get_mut("codec").unwrap().members;
        members
            .remove("Entry")
            .expect("test removes an item present in the source scope");
        members
            .remove("run")
            .expect("test removes the private source item");
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[(
                    "bridge",
                    "use acme:phase1.{PrivateReexported as Repeated}\n",
                )],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let omitted = fixture.symbols.intern("Omitted").unwrap();
        let reexported = fixture.symbols.intern("Reexported").unwrap();
        let private_reexported = fixture.symbols.intern("PrivateReexported").unwrap();
        let repeated = fixture.symbols.intern("Repeated").unwrap();
        let unknown = fixture.symbols.intern("Unknown").unwrap();
        assert_eq!(
            root.imports
                .iter()
                .find(|import| import.name == omitted)
                .expect("omitted item import is retained")
                .res,
            Res::Err
        );
        assert_eq!(
            root.imports
                .iter()
                .find(|import| import.name == reexported)
                .expect("omitted re-export is retained")
                .res,
            Res::Err
        );
        assert_eq!(root.members[&reexported].res, Res::Err);
        let private_reexport_import = root
            .imports
            .iter()
            .find(|import| import.name == private_reexported)
            .expect("private omitted re-export is retained");
        assert_eq!(private_reexport_import.res, Res::Err);
        assert!(
            private_reexport_import.retain_for_conflicts,
            "the privacy diagnostic still retains its error binding"
        );
        let bridge = &scopes.modules[ModuleId::from_raw(1).raw() as usize];
        assert_eq!(
            bridge.scope.get(&repeated).map(|binding| binding.res),
            Some(Res::Err),
            "a later sibling-module import observes the retained error binding; imports: {:?}; diagnostics: {:?}",
            bridge.imports,
            scopes.diagnostics
        );
        assert_eq!(
            root.imports
                .iter()
                .find(|import| import.name == unknown)
                .expect("unknown item import is retained")
                .res,
            Res::Err
        );
        let unresolved = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::UnresolvedImport)
            .collect::<Vec<_>>();
        assert_eq!(unresolved.len(), 1);
        assert_eq!(
            unresolved[0].data.get("name"),
            Some(&Value::String("NotThere".to_owned())),
            "only the arbitrary misspelling remains unresolved"
        );
    }

    #[test]
    fn wit_views_resolve_aliases_items_reexports_and_shadow_warnings() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api/codec as codec_alias\n",
                "use acme:foreign/api/codec.{Entry as Imported, run as imported_run}\n",
                "pub use acme:foreign/api/codec.{Entry as Reexported}\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let mut view =
            generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let interface = view.interfaces.get_mut("codec").unwrap();
        interface.shadowed.push(sai_wit::Shadowed {
            wit_name: "new".to_owned(),
            resource: Some("entry".to_owned()),
            winner: interface.members["Entry"].def,
        });
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let alias = fixture.symbols.intern("codec_alias").unwrap();
        let imported = fixture.symbols.intern("Imported").unwrap();
        let imported_run = fixture.symbols.intern("imported_run").unwrap();
        let reexported = fixture.symbols.intern("Reexported").unwrap();
        let interface = &view.interfaces["codec"];
        let entry = &interface.members["Entry"];
        let run = &interface.members["run"];

        assert_eq!(
            root.scope[&alias].res,
            Res::Def(DefKind::Interface, interface.def),
            "a source interface is replaced by its generated view using canonical provenance"
        );
        assert_eq!(
            root.scope[&imported].res,
            Res::Def(DefKind::Struct, entry.def)
        );
        assert_eq!(
            root.scope[&imported_run].res,
            Res::Def(DefKind::Fn, run.def)
        );
        assert_eq!(
            root.scope[&reexported].res,
            Res::Def(DefKind::Struct, entry.def)
        );
        assert_eq!(root.members[&reexported].visibility, Visibility::Pub);
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::WitItemShadowed)
                .count(),
            1,
            "one warning is emitted for the first binding of a view interface"
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                !matches!(
                    diagnostic.code,
                    Code::FeatureNotImplemented | Code::PrivateItem | Code::PrivateReexport
                )
            }),
            "the active generated view owns the WIT interface and item bindings"
        );
    }

    #[test]
    fn direct_wit_views_report_unknown_items_and_reject_worlds_and_package_roots() {
        let fixture = Fixture::new(
            concat!(
                "use wasi:cli as root_alias\n",
                "use wasi:cli/command as world_alias\n",
                "use wasi:cli/terminal-input\n",
                "use wasi:cli/not-an-interface as missing\n",
            ),
            "wasm32-core",
        );
        let view = wasi_view(&fixture, "cli");
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "wasi:cli",
            view: &view,
            source_def_paths: None,
            directly_visible: true,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&[]),
                false,
                true,
                &[],
                &wit_scopes,
            );

        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::InvalidUseTarget)
                .count(),
            2,
            "the WIT package root and world are not importable interfaces"
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::UnknownWitItem)
                .count(),
            1
        );
        let terminal_input = fixture.symbols.intern("terminal_input").unwrap();
        let imported_interface = view
            .interfaces
            .values()
            .find(|interface| interface.sai_name == terminal_input)
            .expect("WASI CLI terminal-input interface exists");
        assert_eq!(
            scopes.modules[ModuleId::ROOT.raw() as usize].scope[&terminal_input].res,
            Res::Def(DefKind::Interface, imported_interface.def),
            "a kebab-case WIT path segment binds the interface's SAI name"
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::FeatureNotImplemented | Code::UnknownModule
            )
        }));
    }

    #[test]
    fn unknown_wit_item_diagnostic_preserves_declaration_order_and_small_sets() {
        let fixture = Fixture::new("use acme:foreign/fop as missing\n", "wasm32-core");
        let view = wit_view_with_interfaces(&fixture, &["foo", "fob", "very-far-away"]);
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: None,
            directly_visible: true,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &[],
                &wit_scopes,
            );

        let diagnostic = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::UnknownWitItem)
            .expect("unknown WIT interface produces a diagnostic");
        let suggestions = match &diagnostic.data["candidates"] {
            Value::Array(candidates) => candidates
                .iter()
                .map(|candidate| match candidate {
                    Value::String(candidate) => candidate.clone(),
                    _ => panic!("candidate is a string"),
                })
                .collect::<Vec<_>>(),
            _ => panic!("candidates are an array"),
        };
        assert_eq!(
            suggestions,
            ["foo", "fob", "very-far-away"].map(str::to_owned),
            "equidistant suggestions keep WIT declaration order, and all interfaces are shown when the candidate set has at most five members"
        );
    }

    #[test]
    fn missing_generated_origin_suppresses_duplicate_path_diagnostics() {
        let fixture = Fixture::new(
            concat!(
                "use acme:foreign/api/codec as codec_alias\n",
                "use acme:foreign/api.{codec as omitted}\n",
            ),
            "wasm32-core",
        );
        let foreign = ForeignScopeFixture::new(&fixture);
        let api = fixture.symbols.intern("api").unwrap();
        let other = fixture.symbols.intern("other").unwrap();
        let api_path = [DisambiguatedDefPathData {
            data: DefPathData::Module(api),
            disambiguator: 0,
        }];
        let other_origin = intern_path(
            foreign.def_paths.package(),
            &api_path,
            DefPathData::Interface(other),
            0,
            &fixture.packages,
            &fixture.symbols,
            &foreign.def_paths,
        )
        .expect("unrelated generated origin path")
        .to_def_id();
        let view = generated_test_view(&fixture, &foreign.def_paths, "other", other_origin);
        let foreign_scopes = [foreign.scope()];
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );
        let alias = fixture.symbols.intern("codec_alias").unwrap();
        let omitted = fixture.symbols.intern("omitted").unwrap();

        assert_eq!(
            scopes.modules[ModuleId::ROOT.raw() as usize].scope[&alias].res,
            Res::Err,
            "an omitted source interface retains an error binding without a diagnostic"
        );
        assert_eq!(
            scopes.modules[ModuleId::ROOT.raw() as usize].scope[&omitted].res,
            Res::Err,
            "an omitted source interface from a module item list retains an error binding"
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                !matches!(
                    diagnostic.code,
                    Code::UnknownModule
                        | Code::FeatureNotImplemented
                        | Code::PrivateItem
                        | Code::UnresolvedImport
                )
            }),
            "the dependency's own generated-WIT errors own the missing origin"
        );
    }

    #[test]
    fn inactive_dependency_keeps_its_diagnostic_owner_before_wit_lookup() {
        let fixture = Fixture::new("use acme:foreign/api/codec as codec_alias\n", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let view = generated_test_view(&fixture, &foreign.def_paths, "codec", foreign.codec_def_id);
        let foreign_scopes = [foreign.scope()];
        let wit_scopes = [ForeignWitViewScope {
            visible_identity: "acme:foreign",
            view: &view,
            source_def_paths: Some(&foreign.def_paths),
            directly_visible: true,
        }];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: Some(Arc::from(["wasm64-core".to_owned()])),
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_wit_views(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
                &wit_scopes,
            );

        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::InactiveDependency)
                .count(),
            1
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::FeatureNotImplemented | Code::PrivateItem | Code::UnknownModule
            )
        }));
        assert!(
            scopes.modules[ModuleId::ROOT.raw() as usize]
                .imports
                .iter()
                .any(|import| import.inactive && import.res == Res::Err)
        );
    }

    #[test]
    fn foreign_module_and_item_imports_keep_canonical_identity_and_visibility() {
        let source = concat!(
            "use acme:foreign/api as api_alias\n",
            "use acme:foreign/api.{Public as Imported, exported, Forwarded as Relay}\n",
            "pub use acme:foreign/api.{Public as Reexported, Hidden as Leaked}\n",
            "use acme:foreign/api.{Hidden as Inaccessible}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
            );

        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let api_alias = fixture.symbols.intern("api_alias").unwrap();
        let imported = fixture.symbols.intern("Imported").unwrap();
        let exported = fixture.symbols.intern("exported").unwrap();
        let relay = fixture.symbols.intern("Relay").unwrap();
        let reexported = fixture.symbols.intern("Reexported").unwrap();
        let leaked = fixture.symbols.intern("Leaked").unwrap();
        let inaccessible = fixture.symbols.intern("Inaccessible").unwrap();
        let public_name = fixture.symbols.intern("Public").unwrap();
        let api_module = &foreign.scopes.modules[1];
        let public_res = api_module.members[&public_name].res;

        assert_eq!(
            root.scope[&api_alias].res,
            Res::Def(DefKind::Module, api_module.module_def_id.to_def_id(),),
            "foreign module aliases retain the dependency module's canonical DefId"
        );
        assert_eq!(root.scope[&imported].res, public_res);
        assert_eq!(
            root.scope[&exported].res, api_module.members[&exported].res,
            "exported functions remain visible to ordinary external imports"
        );
        assert_eq!(
            root.scope[&relay].res,
            api_module.members[&fixture.symbols.intern("Forwarded").unwrap()].res,
            "imports follow already-finalized dependency re-exports"
        );
        assert_eq!(root.members[&reexported].res, public_res);
        assert_eq!(root.members[&reexported].visibility, Visibility::Pub);
        assert!(!root.members.contains_key(&api_alias));
        assert!(!root.members.contains_key(&imported));
        assert!(!root.members.contains_key(&leaked));
        assert!(!root.scope.contains_key(&inaccessible));
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::PrivateReexport)
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::PrivateItem)
        );
        assert!(
            !scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::FeatureNotImplemented)
        );
    }

    #[test]
    fn unknown_foreign_module_reports_matched_prefix_and_sorted_children() {
        let fixture = Fixture::new("use acme:foreign/api/missing as absent\n", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
            );

        let diagnostic = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::UnknownModule)
            .expect("an unknown suffix in an active foreign source package is diagnosed");
        assert_eq!(
            diagnostic.data.get("matched_prefix"),
            Some(&Value::Array(vec![Value::String("api".to_owned())]))
        );
        assert_eq!(
            diagnostic.data.get("module_candidates"),
            Some(&Value::Array(vec![
                Value::String("alpha".to_owned()),
                Value::String("zebra".to_owned()),
            ]))
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::FeatureNotImplemented)
        );
    }

    #[test]
    fn foreign_interface_targets_are_stage_gated_not_unknown_modules() {
        let fixture = Fixture::new("use acme:foreign/api/codec as codec\n", "wasm32-core");
        let foreign = ForeignScopeFixture::new(&fixture);
        let foreign_scopes = [foreign.scope()];
        let requirements = [PackageUseRequirement {
            identity: "acme:foreign".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package_and_foreign_scopes(
                &[],
                Some(&requirements),
                false,
                true,
                &foreign_scopes,
            );

        let diagnostic = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::FeatureNotImplemented)
            .expect("foreign interface targets are recognized as Stage 4");
        assert_eq!(diagnostic.data.get("stage"), Some(&Value::Integer(4)));
        assert_eq!(
            diagnostic.data.get("feature"),
            Some(&Value::String("interfaces".to_owned()))
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnknownModule)
        );
    }

    #[test]
    fn local_item_imports_keep_definition_identity_and_check_alias_conflicts() {
        let root = concat!(
            "use acme:phase1/model.{PublicType as publicType, public_fn as local_fn, private_fn}\n",
            "use acme:phase1/model.{public_fn as local_fn}\n",
            "use acme:phase1/model.{public_fn as clash}\n",
            "fn clash() {}\n",
            "use acme:phase1/model.{public_fn as publicFn}\n",
            "use acme:phase1/model.{public_fn as I32}\n",
            "use acme:phase1/model.{Missing}\n",
        );
        let fixture = Fixture::new(root, "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[(
            "model",
            "pub type PublicType {}\npub fn public_fn() {}\nfn private_fn() {}\n",
        )]);
        let root_scope = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let model_scope = &scopes.modules[1];
        let public_fn = fixture.symbols.intern("public_fn").unwrap();
        let local_fn = fixture.symbols.intern("local_fn").unwrap();
        let reserved_alias = fixture.symbols.intern("I32").unwrap();
        let private_fn = fixture.symbols.intern("private_fn").unwrap();
        let public_type = fixture.symbols.intern("publicType").unwrap();

        assert_eq!(
            root_scope.scope.get(&local_fn).map(|binding| binding.res),
            model_scope
                .declared
                .get(&public_fn)
                .map(|binding| binding.res),
            "an item import keeps the original definition identity"
        );
        assert_eq!(
            root_scope.scope.get(&private_fn).map(|binding| binding.res),
            model_scope
                .declared
                .get(&private_fn)
                .map(|binding| binding.res),
            "package-private items are importable within their package"
        );
        assert!(!root_scope.members.contains_key(&local_fn));
        assert!(
            root_scope
                .imports
                .iter()
                .any(|import| { import.name == public_type && import.item_index == Some(0) })
        );
        assert!(root_scope.imports.iter().any(|import| {
            import.name == local_fn
                && import.item_index == Some(1)
                && import.res == model_scope.declared[&public_fn].res
        }));
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::RedundantImport)
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::DuplicateBinding)
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::ReservedTypeName)
        );
        assert!(!root_scope.scope.contains_key(&reserved_alias));
        let case_mismatch = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::AliasCaseMismatch)
            .expect("case-mismatched aliases are diagnosed");
        assert_eq!(
            case_mismatch.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(root.find("publicType").unwrap() as u32),
                TextSize::new((root.find("publicType").unwrap() + "publicType".len()) as u32),
            )
            .unwrap()
        );
        let missing = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::UnresolvedImport)
            .expect("missing local items are diagnosed");
        assert_eq!(
            missing.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(root.find("Missing").unwrap() as u32),
                TextSize::new((root.find("Missing").unwrap() + "Missing".len()) as u32),
            )
            .unwrap()
        );
        assert!(matches!(
            missing.data.get("candidates"),
            Some(Value::Array(candidates)) if candidates.is_empty()
        ));
    }

    #[test]
    fn test_only_imports_without_test_analysis_bind_unique_unresolved_resolutions() {
        let source = concat!(
            "use acme:test-support/missing as test_support\n",
            "use acme:test-support.{first as helper}\n",
            "use acme:test-support.{second as helper}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:test-support".to_owned(),
            declaration_order: 0,
            only: Some(Arc::from([
                "wasm64-core".to_owned(),
                "wasm32-wasi".to_owned(),
            ])),
            test: true,
        }];
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[],
            &requirements,
            false,
        );
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];

        assert_eq!(root.imports.len(), 3);
        for (index, import) in root.imports.iter().enumerate() {
            assert!(import.test_only);
            if index == 2 {
                assert_eq!(
                    import.res,
                    Res::Err,
                    "the later duplicate binding becomes erroneous"
                );
            } else {
                assert_eq!(import.res, Res::TestOnly(ImportIndex(index as u32)));
            }
        }
        for name in ["test_support", "helper"] {
            let symbol = fixture.symbols.intern(name).expect("binding name interns");
            assert!(matches!(
                root.scope.get(&symbol).map(|binding| binding.res),
                Some(Res::TestOnly(_))
            ));
        }
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1,
            "separate test-only imports with one binding name conflict"
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::UnknownPackage
                    | Code::UnknownModule
                    | Code::UnresolvedImport
                    | Code::InactiveDependency
            )
        }));
    }

    #[test]
    fn inactive_dependency_reports_ordered_targets_and_suppresses_item_lookup() {
        let source = concat!(
            "use acme:targeted/module.{missing as local_item}\n",
            "use acme:targeted/module as local_module\n",
            "fn local_item() {}\n",
            "fn local_module() {}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:targeted".to_owned(),
            declaration_order: 0,
            only: Some(Arc::from([
                "wasm64-core".to_owned(),
                "wasm32-wasi".to_owned(),
            ])),
            test: false,
        }];
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[],
            &requirements,
            false,
        );
        let diagnostic = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::InactiveDependency)
            .expect("an excluded target reports an inactive dependency");
        let path = "acme:targeted/module";
        let start = source.find(path).unwrap() as u32;
        assert_eq!(
            diagnostic.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(start),
                TextSize::new(start + path.len() as u32)
            )
            .unwrap(),
            "the primary span covers the complete PKG_PATH"
        );
        assert!(
            diagnostic.children().iter().any(|child| {
                child.kind == ChildKind::Help
                    && child.message.contains("`wasm64-core`, `wasm32-wasi`")
                    && child.message.contains("this `use` and the items")
            }),
            "help preserves manifest target order and suggests target filtering"
        );
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        assert_eq!(root.imports.len(), 2);
        assert!(
            root.imports
                .iter()
                .all(|import| { import.res == Res::Err && import.inactive })
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            2,
            "inactive module and item bindings conflict with declarations"
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::UnknownModule
                && diagnostic.code != Code::UnresolvedImport
                && diagnostic.code != Code::UnknownPackage
        }));
    }

    #[test]
    fn declared_foreign_dependencies_are_stage_gated_and_retain_only_conflict_bindings() {
        let source = concat!(
            "use acme:declared/module as panic\n",
            "use acme:declared/module.{missing as helper}\n",
            "fn panic() {}\n",
            "fn helper() {}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:declared".to_owned(),
            declaration_order: 0,
            only: None,
            test: false,
        }];
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[],
            &requirements,
            false,
        );
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let feature_diagnostics = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::FeatureNotImplemented)
            .collect::<Vec<_>>();

        assert_eq!(feature_diagnostics.len(), 2);
        for diagnostic in feature_diagnostics {
            let primary = diagnostic.primary().expect("feature diagnostic span");
            let spelling = &source[primary.span.range.start().raw() as usize
                ..primary.span.range.end().raw() as usize];
            assert_eq!(spelling, "acme:declared");
            assert_eq!(diagnostic.data.get("stage"), Some(&Value::Integer(3)));
            assert_eq!(
                diagnostic.data.get("feature"),
                Some(&Value::String("dependencies".to_owned()))
            );
        }
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::UnknownPackage | Code::UnknownModule | Code::UnresolvedImport
            )
        }));
        assert_eq!(root.imports.len(), 2);
        assert!(root.imports.iter().all(|import| {
            import.res == Res::Err && import.retain_for_conflicts && !import.inactive
        }));
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            2,
            "both syntax-derived bindings still conflict with declarations"
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::RedundantImport && diagnostic.code != Code::ShadowsPrelude
        }));
    }

    #[test]
    fn unknown_foreign_packages_report_bounded_ordered_candidates_without_cascades() {
        let source = "use acme:foa/module.{Missing as selected}\n";
        let fixture = Fixture::new(source, "wasm32-core");
        let mut requirements = ('b'..='z')
            .rev()
            .take(12)
            .enumerate()
            .map(|(order, suffix)| PackageUseRequirement {
                identity: format!("acme:fo{suffix}"),
                declaration_order: order as u32,
                only: None,
                test: false,
            })
            .collect::<Vec<_>>();
        requirements.push(PackageUseRequirement {
            identity: "acme:xyz".to_owned(),
            declaration_order: 12,
            only: None,
            test: false,
        });
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[],
            &requirements,
            false,
        );
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let unknown = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::UnknownPackage)
            .expect("undeclared identity is diagnosed");
        let primary = unknown.primary().expect("unknown package span");
        let spelling = &source
            [primary.span.range.start().raw() as usize..primary.span.range.end().raw() as usize];
        assert_eq!(spelling, "acme:foa");
        let candidates = (('b'..='z').rev())
            .take(10)
            .map(|suffix| Value::String(format!("acme:fo{suffix}")))
            .collect::<Vec<_>>();
        assert_eq!(
            unknown.data.get("name"),
            Some(&Value::String("acme:foa".to_owned()))
        );
        assert_eq!(
            unknown.data.get("candidates"),
            Some(&Value::Array(candidates))
        );
        assert!(unknown.children().iter().any(|child| {
            child.kind == ChildKind::Help && child.message.contains("similar packages:")
        }));
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::FeatureNotImplemented | Code::UnknownModule | Code::UnresolvedImport
            )
        }));
        assert_eq!(root.imports.len(), 1);
        assert_eq!(root.imports[0].res, Res::Err);
        assert!(root.imports[0].retain_for_conflicts);
        let selected = fixture.symbols.intern("selected").expect("alias interns");
        assert_eq!(
            root.scope.get(&selected).map(|binding| binding.res),
            Some(Res::Err),
            "a failed foreign import poisons later references without a cascade"
        );
    }

    #[test]
    fn foreign_classification_requires_a_valid_manifest_and_preserves_toolchain_packages() {
        let source = concat!(
            "use other:package/module as external\n",
            "use sai:core/fmt as fmt\n",
            "use sai:alloc/string as strings\n",
            "use wasi:io/error as io_error\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (without_manifest, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package(
                &[],
                None,
                false,
                true,
            );
        assert!(without_manifest.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::UnknownPackage
                && diagnostic.code != Code::FeatureNotImplemented
        }));

        let (with_valid_empty_manifest, _) = fixture
            .collect_with_local_modules_and_paths_and_optional_requirements_for_package(
                &[],
                Some(&[]),
                false,
                true,
            );
        assert_eq!(
            with_valid_empty_manifest
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::UnknownPackage)
                .count(),
            1,
            "a valid empty requirement list classifies the undeclared foreign package"
        );
        assert!(
            with_valid_empty_manifest
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::FeatureNotImplemented),
        );
        let unknown = with_valid_empty_manifest
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::UnknownPackage)
            .expect("the only unknown is the undeclared foreign identity");
        assert_eq!(
            unknown.data.get("name"),
            Some(&Value::String("other:package".to_owned()))
        );
    }

    #[test]
    fn test_analysis_does_not_reexport_test_only_deferred_items() {
        let source = "pub use acme:phase1/bridge.{helper}\n";
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:test-support".to_owned(),
            declaration_order: 0,
            only: None,
            test: true,
        }];
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[("bridge", "pub use acme:test-support.{missing as helper}\n")],
            &requirements,
            true,
        );
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let helper = fixture
            .symbols
            .intern("helper")
            .expect("helper name interns");

        assert!(!root.members.contains_key(&helper));
        assert_eq!(
            root.imports[0].res,
            Res::Err,
            "the local re-export cannot resolve through a test-only pub use"
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::UnresolvedImport)
                .count(),
            1,
            "test-only deferred items do not mask the missing local member"
        );
    }

    #[test]
    fn test_dependency_target_restrictions_apply_only_during_test_analysis() {
        let source = "use acme:test-support/module.{missing as local}\n";
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:test-support".to_owned(),
            declaration_order: 0,
            only: Some(Arc::from(["wasm32-wasi".to_owned()])),
            test: true,
        }];

        let (without_tests, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[],
            &requirements,
            false,
        );
        assert!(without_tests.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::InactiveDependency
                && diagnostic.code != Code::UnknownModule
                && diagnostic.code != Code::UnresolvedImport
        }));
        assert!(without_tests.modules[0].imports[0].test_only);
        assert!(matches!(
            without_tests.modules[0].imports[0].res,
            Res::TestOnly(_)
        ));

        let (with_tests, _) =
            fixture.collect_with_local_modules_and_paths_and_requirements(&[], &requirements, true);
        let inactive = with_tests
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::InactiveDependency)
            .expect("test analysis applies a test dependency's target restriction");
        assert_eq!(
            with_tests.modules[0].imports[0].res,
            Res::Err,
            "an inactive test edge is retained as an erroneous test-only binding"
        );
        assert!(with_tests.modules[0].imports[0].test_only);
        let path = "acme:test-support/module";
        let start = source.find(path).unwrap() as u32;
        assert_eq!(
            inactive.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(start),
                TextSize::new(start + path.len() as u32)
            )
            .unwrap()
        );
    }

    #[test]
    fn test_dependency_use_in_a_non_root_package_is_unavailable_without_cascades() {
        let source = "use acme:test-support.{missing as local}\nfn local() {}\n";
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:test-support".to_owned(),
            declaration_order: 0,
            only: Some(Arc::from(["wasm32-wasi".to_owned()])),
            test: true,
        }];
        let (scopes, _) = fixture
            .collect_with_local_modules_and_paths_and_requirements_for_package(
                &[],
                &requirements,
                true,
                false,
            );
        let diagnostic = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::TestDependencyUnavailable)
            .expect("non-root test analysis reports the unavailable test edge");
        let path = "acme:test-support";
        let start = source.find(path).unwrap() as u32;
        assert_eq!(
            diagnostic.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(start),
                TextSize::new(start + path.len() as u32)
            )
            .unwrap(),
            "the diagnostic covers the complete PKG_PATH"
        );
        assert!(diagnostic.children().iter().any(|child| {
            child.kind == ChildKind::Help
                && child.message.contains("only for the root package")
                && child.message.contains("`sai test`")
        }));
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        assert_eq!(root.imports.len(), 1);
        assert!(root.imports[0].test_only);
        assert_eq!(
            root.imports[0].res,
            Res::TestOnly(ImportIndex(0)),
            "the unavailable binding is retained to avoid reference cascades"
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == Code::DuplicateBinding })
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            !matches!(
                diagnostic.code,
                Code::InactiveDependency
                    | Code::UnknownPackage
                    | Code::UnknownModule
                    | Code::UnresolvedImport
            )
        }));
    }

    #[test]
    fn public_test_dependency_use_is_diagnosed_but_keeps_syntax_bindings() {
        let source = "pub use acme:test-support.{first as helper, second as helper}\n";
        let fixture = Fixture::new(source, "wasm32-core");
        let requirements = [PackageUseRequirement {
            identity: "acme:test-support".to_owned(),
            declaration_order: 0,
            only: None,
            test: true,
        }];
        let (scopes, _) = fixture.collect_with_local_modules_and_paths_and_requirements(
            &[],
            &requirements,
            false,
        );
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let diagnostic = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::TestDependencyOutsideTest)
            .expect("pub test-only use is rejected in every build");
        let path = "acme:test-support";
        let start = source.find(path).unwrap() as u32;
        assert_eq!(
            diagnostic.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(start),
                TextSize::new(start + path.len() as u32)
            )
            .unwrap(),
            "the diagnostic points at the full PKG_PATH"
        );
        assert_eq!(root.imports.len(), 2);
        assert!(root.imports.iter().all(|import| import.test_only));
        assert!(matches!(root.imports[0].res, Res::TestOnly(_)));
        assert_eq!(root.imports[1].res, Res::Err);
        assert!(
            root.members.is_empty(),
            "test-only names are not re-exports"
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::DuplicateBinding),
            "duplicate test-only bindings remain visible to scope insertion"
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::UnresolvedImport && diagnostic.code != Code::UnknownModule
        }));
    }

    #[test]
    fn local_interface_item_imports_use_canonical_ids_and_inherit_visibility() {
        let source = concat!(
            "pub interface codec {\n",
            "    type Request {}\n",
            "    fn send()\n",
            "}\n",
            "use acme:phase1/codec.{Request, send}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, paths) = fixture.collect_with_local_modules_and_paths(&[]);
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let codec = fixture.symbols.intern("codec").unwrap();
        let request = fixture.symbols.intern("Request").unwrap();
        let send = fixture.symbols.intern("send").unwrap();
        let interface = match root.declared[&codec].res {
            Res::Def(DefKind::Interface, def_id) => def_id,
            resolution => panic!("expected local interface definition, got {resolution:?}"),
        };
        let interface_scope = &scopes.interfaces[&interface];
        let request_binding = &interface_scope.members[&request];
        let send_binding = &interface_scope.members[&send];

        assert_eq!(request_binding.visibility, Visibility::Pub);
        assert_eq!(send_binding.visibility, Visibility::Pub);
        assert_eq!(root.scope[&request].res, request_binding.res);
        assert_eq!(root.scope[&send].res, send_binding.res);
        assert!(!root.members.contains_key(&request));
        assert!(!root.members.contains_key(&send));
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnresolvedImport)
        );

        let request_def = match request_binding.res {
            Res::Def(DefKind::Struct, def_id) => def_id,
            resolution => panic!("expected interface record, got {resolution:?}"),
        };
        let send_def = match send_binding.res {
            Res::Def(DefKind::Fn, def_id) => def_id,
            resolution => panic!("expected interface function, got {resolution:?}"),
        };
        let interface_path = paths.resolve_def_id(interface).unwrap().unwrap();
        let request_path = paths.resolve_def_id(request_def).unwrap().unwrap();
        let send_path = paths.resolve_def_id(send_def).unwrap().unwrap();
        assert_eq!(
            request_path.data().get(..interface_path.data().len()),
            Some(interface_path.data())
        );
        assert_eq!(
            request_path.data().last().unwrap().data,
            DefPathData::TypeNs(request)
        );
        assert_eq!(
            send_path.data().get(..interface_path.data().len()),
            Some(interface_path.data())
        );
        assert_eq!(
            send_path.data().last().unwrap().data,
            DefPathData::ValueNs(send)
        );
        let interface_entry = fixture
            .filtered
            .item_tree
            .items
            .iter()
            .find(|entry| entry.kind == ItemTreeKind::Interface && entry.name == codec)
            .unwrap();
        for (name, path) in [(request, request_path), (send, send_path)] {
            let member = interface_entry
                .children
                .iter()
                .find(|entry| entry.name == name)
                .unwrap();
            let expected_component = interface_member_path_component(member).unwrap();
            let expected_disambiguator =
                interface_member_path_disambiguator(interface_entry, member).unwrap();
            assert_eq!(path.data().last().unwrap().data, expected_component);
            assert_eq!(
                path.data().last().unwrap().disambiguator,
                expected_disambiguator
            );
        }
    }

    #[test]
    fn local_interface_imports_cover_all_module_member_kinds() {
        let source = concat!(
            "pub interface codec {\n",
            "    type Request {}\n",
            "    type RequestAlias = Request\n",
            "    enum State { Ready }\n",
            "    resource Stream { fn close() }\n",
            "    fn send()\n",
            "}\n",
            "use acme:phase1/codec as api.{Request, RequestAlias, State, Stream, send}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, paths) = fixture.collect_with_local_modules_and_paths(&[]);
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let codec = fixture.symbols.intern("codec").unwrap();
        let imported: [(&str, DefKind, fn(Symbol) -> DefPathData); 5] = [
            ("Request", DefKind::Struct, DefPathData::TypeNs),
            ("RequestAlias", DefKind::Alias, DefPathData::TypeNs),
            ("State", DefKind::Enum, DefPathData::TypeNs),
            ("Stream", DefKind::Resource, DefPathData::TypeNs),
            ("send", DefKind::Fn, DefPathData::ValueNs),
        ];
        let interface = match root.declared[&codec].res {
            Res::Def(DefKind::Interface, def_id) => def_id,
            resolution => panic!("expected local interface definition, got {resolution:?}"),
        };
        let interface_path = paths.resolve_def_id(interface).unwrap().unwrap();
        let interface_scope = &scopes.interfaces[&interface];
        let alias = fixture.symbols.intern("api").unwrap();
        assert_eq!(root.scope[&alias].res, root.declared[&codec].res);

        for (name, kind, component) in imported {
            let name_symbol = fixture.symbols.intern(name).unwrap();
            let member = &interface_scope.members[&name_symbol];
            let imported_binding = &root.scope[&name_symbol];
            assert_eq!(imported_binding.res, member.res);
            assert_eq!(member.visibility, Visibility::Pub);
            assert!(!root.members.contains_key(&name_symbol));
            let def_id = match member.res {
                Res::Def(actual_kind, def_id) => {
                    assert_eq!(actual_kind, kind);
                    def_id
                }
                resolution => panic!("expected interface item definition, got {resolution:?}"),
            };
            let path = paths.resolve_def_id(def_id).unwrap().unwrap();
            assert_eq!(
                path.data().get(..interface_path.data().len()),
                Some(interface_path.data())
            );
            assert_eq!(path.data().last().unwrap().data, component(name_symbol));
        }
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnresolvedImport)
        );
    }

    #[test]
    fn local_interface_duplicates_keep_first_member_and_report_the_later_name() {
        let source = concat!(
            "interface codec {\n",
            "    type State {}\n",
            "    enum State { Ready }\n",
            "}\n",
            "use acme:phase1/codec.{State}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[]);
        let root = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let codec = fixture.symbols.intern("codec").unwrap();
        let state = fixture.symbols.intern("State").unwrap();
        let interface = match root.declared[&codec].res {
            Res::Def(DefKind::Interface, def_id) => def_id,
            resolution => panic!("expected local interface definition, got {resolution:?}"),
        };
        let member = &scopes.interfaces[&interface].members[&state];
        assert!(matches!(member.res, Res::Def(DefKind::Struct, _)));
        assert_eq!(root.scope[&state].res, member.res);
        let duplicates = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(
            duplicates[0].primary().unwrap().span.range.start().raw(),
            source.find("enum State").unwrap() as u32 + "enum ".len() as u32
        );
        assert!(duplicates[0].related().iter().any(|related| matches!(
            related,
            Related::DeclaredHere { location, .. }
                if location.span.range.start().raw() == source.find("type State").unwrap() as u32 + "type ".len() as u32
        )));
    }

    #[test]
    fn local_interface_public_reexports_preserve_identity_and_private_ones_fail() {
        let root = concat!(
            "pub interface codec { type Request {} }\n",
            "interface private_api { type Hidden {} }\n",
            "pub use acme:phase1/codec.{Request as PublicRequest}\n",
            "pub use acme:phase1/private_api.{Hidden as Leaked}\n",
        );
        let fixture = Fixture::new(root, "wasm32-core");
        let scopes = fixture
            .collect_with_local_modules(&[("consumer", "use acme:phase1.{PublicRequest}\n")]);
        let root_scope = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let consumer_scope = &scopes.modules[1];
        let codec = fixture.symbols.intern("codec").unwrap();
        let request = fixture.symbols.intern("Request").unwrap();
        let public_request = fixture.symbols.intern("PublicRequest").unwrap();
        let leaked = fixture.symbols.intern("Leaked").unwrap();
        let consumer_request = fixture.symbols.intern("PublicRequest").unwrap();
        let interface = match root_scope.declared[&codec].res {
            Res::Def(DefKind::Interface, def_id) => def_id,
            resolution => panic!("expected local interface definition, got {resolution:?}"),
        };
        let request_res = scopes.interfaces[&interface].members[&request].res;
        let reexport = &root_scope.members[&public_request];
        assert_eq!(reexport.res, request_res);
        assert_eq!(reexport.visibility, Visibility::Pub);
        assert_eq!(consumer_scope.scope[&consumer_request].res, request_res);
        assert!(!root_scope.members.contains_key(&leaked));
        assert!(root_scope.imports.iter().any(|import| {
            import.name == leaked && import.res == Res::Err && import.item_index == Some(0)
        }));
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::PrivateReexport)
                .count(),
            1
        );
    }

    #[test]
    fn local_pub_use_chains_populate_members_and_preserve_definition_identity() {
        let fixture = Fixture::new("use acme:phase1/bridge.{public_fn}\n", "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[
            ("model", "pub fn public_fn() {}\n"),
            (
                "facade",
                "pub use acme:phase1/model.{public_fn as from_model}\n",
            ),
            (
                "bridge",
                "pub use acme:phase1/facade.{from_model as public_fn}\n",
            ),
        ]);
        let root_scope = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let model_scope = &scopes.modules[1];
        let facade_scope = &scopes.modules[2];
        let bridge_scope = &scopes.modules[3];
        let public_fn = fixture.symbols.intern("public_fn").unwrap();
        let from_model = fixture.symbols.intern("from_model").unwrap();
        let definition = model_scope.declared[&public_fn].res;

        for (scope, name) in [(facade_scope, from_model), (bridge_scope, public_fn)] {
            let member = scope.members.get(&name).expect("pub use becomes a member");
            assert_eq!(member.res, definition);
            assert_eq!(member.visibility, Visibility::Pub);
            assert!(matches!(member.origin, BindingOrigin::PubUse { .. }));
        }
        assert_eq!(root_scope.scope[&public_fn].res, definition);
        assert!(matches!(
            root_scope.scope[&public_fn].origin,
            BindingOrigin::Use { .. }
        ));
        assert_eq!(root_scope.scope[&public_fn].visibility, Visibility::Private);
        assert!(!root_scope.members.contains_key(&public_fn));
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnresolvedImport)
        );
    }

    #[test]
    fn failed_reexports_do_not_hide_later_successful_members_or_become_suggestions() {
        let root = concat!(
            "use acme:phase1/facade.{item}\n",
            "use acme:phase1/facade.{deferred}\n",
            "use acme:phase1/facade.{typo}\n",
        );
        let fixture = Fixture::new(root, "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[
            ("model", "pub fn live() {}\n"),
            (
                "facade",
                concat!(
                    "pub use acme:phase1/model.{Missing as item}\n",
                    "pub use acme:phase1/model.{live as item}\n",
                    "pub use foreign:package/remote.{Remote as deferred}\n",
                    "pub use acme:phase1/model.{live as deferred}\n",
                    "pub use acme:phase1/model.{Missing as typo}\n",
                ),
            ),
        ]);
        let item = fixture.symbols.intern("item").unwrap();
        let deferred = fixture.symbols.intern("deferred").unwrap();
        let typo = fixture.symbols.intern("typo").unwrap();
        let live = fixture.symbols.intern("live").unwrap();
        let root_scope = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let model_scope = &scopes.modules[1];
        let facade_scope = &scopes.modules[2];

        assert_eq!(
            root_scope.scope.get(&item).map(|binding| binding.res),
            model_scope.declared.get(&live).map(|binding| binding.res),
            "the later successful pub use is part of X(M)"
        );
        assert_eq!(
            facade_scope.members.get(&item).map(|binding| binding.res),
            model_scope.declared.get(&live).map(|binding| binding.res)
        );
        assert_eq!(
            root_scope.scope.get(&deferred).map(|binding| binding.res),
            model_scope.declared.get(&live).map(|binding| binding.res),
            "a deferred foreign candidate cannot hide a known local member"
        );
        assert!(!facade_scope.members.contains_key(&typo));
        let root_typo_import = root_scope
            .imports
            .iter()
            .find(|import| import.name == typo)
            .expect("the root typo import is recorded");
        assert_eq!(root_typo_import.res, Res::Err);
        let root_typo_start = root.find("typo").unwrap() as u32;
        let unresolved_root_typo = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.code == Code::UnresolvedImport
                    && diagnostic
                        .primary()
                        .is_some_and(|location| location.span.file == fixture.file)
                    && diagnostic.primary().unwrap().span.range.start().raw() == root_typo_start
            })
            .expect("the missing root typo import is diagnosed");
        assert_eq!(
            unresolved_root_typo.data.get("candidates"),
            Some(&Value::Array(Vec::new())),
            "a failed pub use must not be offered as a member candidate"
        );
    }

    #[test]
    fn module_alias_and_item_import_conflicts_follow_source_order() {
        let root = concat!(
            "use acme:phase1/model.{public_fn as shared}\n",
            "use acme:phase1/other as shared\n",
        );
        let fixture = Fixture::new(root, "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[
            ("model", "pub fn public_fn() {}\n"),
            ("other", "pub fn other_fn() {}\n"),
        ]);
        let shared = fixture.symbols.intern("shared").unwrap();
        let public_fn = fixture.symbols.intern("public_fn").unwrap();
        let root_scope = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let model_scope = &scopes.modules[1];
        let duplicate = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::DuplicateBinding)
            .expect("the later alias conflicts with the earlier item import");
        assert_eq!(
            duplicate.primary().unwrap().span.range.start().raw(),
            root.rfind("shared").unwrap() as u32
        );
        assert_eq!(
            root_scope.scope.get(&shared).map(|binding| binding.res),
            model_scope
                .declared
                .get(&public_fn)
                .map(|binding| binding.res),
            "the earlier source binding remains in scope"
        );
        assert_eq!(root_scope.imports[0].res, root_scope.scope[&shared].res);
        assert_eq!(root_scope.imports[1].res, Res::Err);
    }

    #[test]
    fn local_pub_use_members_survive_local_scope_alias_collisions() {
        let fixture = Fixture::new("use acme:phase1/facade.{public_fn}\n", "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[
            ("model", "pub fn public_fn() {}\n"),
            (
                "facade",
                "pub use acme:phase1/model as public_fn.{public_fn}\n",
            ),
        ]);
        let public_fn = fixture.symbols.intern("public_fn").unwrap();
        let facade_scope = &scopes.modules[2];
        let model_scope = &scopes.modules[1];

        assert_eq!(
            facade_scope.members[&public_fn].res,
            model_scope.declared[&public_fn].res
        );
        assert!(matches!(
            facade_scope.scope[&public_fn].res,
            Res::Def(DefKind::Module, _)
        ));
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnresolvedImport)
        );
    }

    #[test]
    fn private_reexports_and_reexport_cycles_have_distinct_diagnostics() {
        let private_fixture = Fixture::new("use acme:phase1/facade.{secret}\n", "wasm32-core");
        let private_scopes = private_fixture.collect_with_local_modules(&[
            ("model", "fn secret() {}\n"),
            ("facade", "pub use acme:phase1/model.{secret}\n"),
        ]);
        assert_eq!(
            private_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::PrivateReexport)
                .count(),
            1
        );
        assert_eq!(
            private_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::UnresolvedImport)
                .count(),
            1,
            "the failed re-export is absent from its member namespace"
        );

        let cycle_fixture = Fixture::new("use acme:phase1/a.{from_b}\n", "wasm32-core");
        let cycle_scopes = cycle_fixture.collect_with_local_modules(&[
            ("a", "pub use acme:phase1/b.{from_a as from_b}\n"),
            ("b", "pub use acme:phase1/a.{from_b as from_a}\n"),
        ]);
        let cycles = cycle_scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::ReexportCycle)
            .collect::<Vec<_>>();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].related().len(), 1);
        assert!(
            cycle_scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnresolvedImport)
        );
    }

    #[test]
    fn interface_member_reexports_can_follow_a_cyclic_candidate() {
        let root = concat!(
            "pub interface codec { type Item {} }\n",
            "use acme:phase1/a.{item}\n",
        );
        let fixture = Fixture::new(root, "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[
            (
                "a",
                concat!(
                    "pub use acme:phase1/b.{other as item}\n",
                    "pub use acme:phase1/codec.{Item as item}\n",
                ),
            ),
            ("b", "pub use acme:phase1/a.{item as other}\n"),
        ]);

        let root_scope = &scopes.modules[ModuleId::ROOT.raw() as usize];
        let a_scope = &scopes.modules[1];
        let codec = fixture.symbols.intern("codec").unwrap();
        let item = fixture.symbols.intern("item").unwrap();
        let interface_item = fixture.symbols.intern("Item").unwrap();
        let interface = match root_scope.declared[&codec].res {
            Res::Def(DefKind::Interface, def_id) => def_id,
            resolution => panic!("expected local interface definition, got {resolution:?}"),
        };
        let canonical_item = scopes.interfaces[&interface].members[&interface_item].res;

        assert_eq!(a_scope.members[&item].res, canonical_item);
        assert_eq!(root_scope.scope[&item].res, canonical_item);
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ReexportCycle)
                .count(),
            1
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::UnresolvedImport)
        );
    }

    #[test]
    fn missing_local_interface_members_are_checked_but_foreign_imports_remain_deferred() {
        let source = concat!(
            "interface codec {}\n",
            "use acme:phase1/codec.{Image}\n",
            "use foreign:package/remote.{Remote}\n",
            "use acme:phase1/facade.{Image}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let scopes = fixture
            .collect_with_local_modules(&[("facade", "pub use acme:phase1/codec.{Image}\n")]);

        let unresolved = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::UnresolvedImport)
            .collect::<Vec<_>>();
        assert!(!unresolved.is_empty());
        let local_member_start = source.find("Image").unwrap() as u32;
        assert!(unresolved.iter().any(|diagnostic| {
            diagnostic
                .primary()
                .is_some_and(|location| location.span.range.start().raw() == local_member_start)
        }));
        let foreign_import_start = source.find("use foreign").unwrap() as u32;
        let foreign_import_end = foreign_import_start
            + source[foreign_import_start as usize..].find('\n').unwrap() as u32;
        assert!(unresolved.iter().all(|diagnostic| {
            !diagnostic.primary().is_some_and(|location| {
                let start = location.span.range.start().raw();
                let end = location.span.range.end().raw();
                location.span.file == fixture.file
                    && start < foreign_import_end
                    && foreign_import_start < end
            })
        }));
        assert!(
            scopes.modules[0]
                .imports
                .iter()
                .all(|import| { import.item_index.is_some() && import.res == Res::Err })
        );
        assert!(
            scopes.modules[1]
                .imports
                .iter()
                .all(|import| { import.item_index.is_some() && import.res == Res::Err })
        );
    }

    #[test]
    fn unresolved_import_candidates_use_distance_then_source_order_and_are_capped() {
        let root = "use acme:phase1/model.{fo}\n";
        let fixture = Fixture::new(root, "wasm32-core");
        let scopes = fixture.collect_with_local_modules(&[(
            "model",
            "pub fn foo() {}\npub fn of() {}\npub fn foa() {}\npub fn fob() {}\n",
        )]);
        let missing = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::UnresolvedImport)
            .expect("typo is unresolved");
        assert_eq!(
            missing.data.get("candidates"),
            Some(&Value::Array(vec![
                Value::String("foo".to_owned()),
                Value::String("of".to_owned()),
                Value::String("foa".to_owned()),
            ]))
        );
        assert!(
            missing
                .children()
                .iter()
                .any(|child| child.message == "similar names: `foo`, `of`, `foa`")
        );
    }

    fn assert_path_already_interned(paths: &DefPathInterner, expected: DefPath) {
        let length = paths.len().unwrap();
        let id = paths.intern(expected.clone()).unwrap();
        assert_eq!(paths.len().unwrap(), length);
        assert_eq!(paths.resolve(id).unwrap(), Some(expected));
    }

    #[test]
    fn interface_name_conflicts_only_with_an_exact_module_file_child() {
        let symbols = Interner::new();
        let codec = symbols.intern("codec").unwrap();
        let parent = symbols.intern("parent").unwrap();
        let nested_module = ModuleData {
            path: vec![parent],
            file: FileId::new(42),
            parent_dir: Some(super::super::ModuleId::ROOT),
            children: BTreeMap::from([(
                "codec".to_owned(),
                ChildEntry::Module(super::super::ModuleId::from_raw(2)),
            )]),
        };
        assert!(interface_conflicts_with_module_file(&nested_module, codec, &symbols).unwrap());

        let module_and_namespace = ModuleData {
            children: BTreeMap::from([(
                "codec".to_owned(),
                ChildEntry::Both(
                    super::super::ModuleId::from_raw(2),
                    super::super::NamespaceId::from_raw(0),
                ),
            )]),
            ..nested_module.clone()
        };
        assert!(
            interface_conflicts_with_module_file(&module_and_namespace, codec, &symbols).unwrap()
        );

        let namespace_only = ModuleData {
            children: BTreeMap::from([(
                "codec".to_owned(),
                ChildEntry::Namespace(super::super::NamespaceId::from_raw(0)),
            )]),
            ..nested_module.clone()
        };
        assert!(!interface_conflicts_with_module_file(&namespace_only, codec, &symbols).unwrap());
        assert!(!interface_conflicts_with_module_file(&nested_module, parent, &symbols).unwrap());
        assert!(
            !interface_conflicts_with_module_file(&nested_module, Symbol::ERROR, &symbols).unwrap()
        );
    }

    #[test]
    fn shadowable_prelude_catalog_matches_spec_16() {
        let shadowable = [
            "Array",
            "Str",
            "Slice",
            "SliceMut",
            "Option",
            "Some",
            "None",
            "Result",
            "Ok",
            "Err",
            "Ordering",
            "String",
            "Vec",
            "Bytes",
            "Box",
            "Copy",
            "Clone",
            "Default",
            "PartialEq",
            "Eq",
            "PartialOrd",
            "Ord",
            "Hash",
            "From",
            "TryFrom",
            "Add",
            "Sub",
            "Mul",
            "Div",
            "Rem",
            "Neg",
            "BitAnd",
            "BitOr",
            "BitXor",
            "BitNot",
            "Index",
            "IndexMut",
            "Fn",
            "FnMut",
            "FnOnce",
            "Drop",
            "IntoIterator",
            "Iterator",
            "FromIterator",
            "Format",
            "ToString",
            "Future",
            "Stream",
            "Arbitrary",
            "panic",
            "unreachable",
        ];
        for name in shadowable {
            assert!(is_shadowable_prelude_name(name), "{name}");
        }

        for name in [
            "I8", "I16", "I32", "I64", "U8", "U16", "U32", "U64", "ISize", "USize", "F32", "F64",
            "Bool", "Byte", "Char", "Int", "UInt", "Never", "Send", "Share", "Writer", "Hasher",
            "Poll",
        ] {
            assert!(
                !is_shadowable_prelude_name(name),
                "{name} is reserved or absent from the prelude"
            );
        }
    }

    #[test]
    fn declarations_warn_on_shadowing_prelude_names_after_reserved_and_duplicate_checks() {
        let source = concat!(
            "type Option {}\n",
            "fn panic() {}\n",
            "type I32 {}\n",
            "type Send {}\n",
            "type LocalOnly {}\n",
            "type Option {}\n",
            "@target(\"wasm64-core\")\n",
            "type Vec {}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, _) = fixture.collect();
        let module = &scopes.modules[0];
        let shadows = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
            .collect::<Vec<_>>();

        assert_eq!(shadows.len(), 2, "{:?}", scopes.diagnostics);
        let shadow_spans = shadows
            .iter()
            .map(|diagnostic| diagnostic.primary().unwrap().span.range)
            .collect::<Vec<_>>();
        let expected_shadow_spans = ["Option", "panic"].map(|name| {
            let start = source.find(name).unwrap() as u32;
            TextRange::new(
                TextSize::new(start),
                TextSize::new(start + name.len() as u32),
            )
            .unwrap()
        });
        assert_eq!(shadow_spans, expected_shadow_spans);

        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ReservedTypeName)
                .count(),
            2
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1
        );

        for name in ["Option", "panic", "LocalOnly"] {
            assert!(
                module
                    .declared
                    .contains_key(&fixture.symbols.intern(name).unwrap()),
                "{name} should be bound"
            );
        }
        for name in ["I32", "Send", "Vec"] {
            assert!(
                !module
                    .declared
                    .contains_key(&fixture.symbols.intern(name).unwrap()),
                "{name} should not be bound for this target"
            );
        }
    }

    #[test]
    fn local_item_imports_distinguish_prelude_reimports_from_shadowing_aliases() {
        let local_source = "use acme:phase1/model.{PublicType as Option}\n";
        let local_fixture = Fixture::new(local_source, "wasm32-core");
        let local_scopes =
            local_fixture.collect_with_local_modules(&[("model", "pub type PublicType {}\n")]);
        let local_shadow = local_scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
            .expect("a different local item shadows the prelude name");
        let alias_start = local_source.rfind("Option").unwrap() as u32;
        assert_eq!(
            local_shadow.primary().unwrap().span.range,
            TextRange::new(
                TextSize::new(alias_start),
                TextSize::new(alias_start + "Option".len() as u32),
            )
            .unwrap()
        );
        assert_eq!(
            local_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::RedundantImport)
                .count(),
            0
        );

        let import_before_declaration =
            "use acme:phase1/model.{PublicType as Option}\ntype Option {}\n";
        let import_first_fixture = Fixture::new(import_before_declaration, "wasm32-core");
        let import_first_scopes = import_first_fixture
            .collect_with_local_modules(&[("model", "pub type PublicType {}\n")]);
        let import_first_shadow = import_first_scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
            .expect("the first item import shadows the prelude");
        let import_alias_start =
            (import_before_declaration.find(" as Option").unwrap() + " as ".len()) as u32;
        assert_eq!(
            import_first_shadow.primary().unwrap().span.range.start(),
            TextSize::new(import_alias_start)
        );
        assert_eq!(
            import_first_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
                .count(),
            1,
            "the later duplicate declaration does not add a second shadow warning"
        );
        assert_eq!(
            import_first_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1
        );

        let declaration_before_import =
            "type Option {}\nuse acme:phase1/model.{PublicType as Option}\n";
        let declaration_first_fixture = Fixture::new(declaration_before_import, "wasm32-core");
        let declaration_first_scopes = declaration_first_fixture
            .collect_with_local_modules(&[("model", "pub type PublicType {}\n")]);
        let declaration_first_shadow = declaration_first_scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
            .expect("the first declaration shadows the prelude");
        assert_eq!(
            declaration_first_shadow
                .primary()
                .unwrap()
                .span
                .range
                .start(),
            TextSize::new(declaration_before_import.find("Option").unwrap() as u32)
        );
        assert_eq!(
            declaration_first_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
                .count(),
            1,
            "the later duplicate import does not add a second shadow warning"
        );

        let module_alias_before_declaration = "use acme:phase1/panic\nfn panic() {}\n";
        let module_alias_first_fixture =
            Fixture::new(module_alias_before_declaration, "wasm32-core");
        let module_alias_first_scopes = module_alias_first_fixture
            .collect_with_local_modules(&[("panic", "fn recover() {}\n")]);
        let module_alias_first_shadow = module_alias_first_scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
            .expect("the first module alias shadows the prelude");
        assert_eq!(
            module_alias_first_shadow
                .primary()
                .unwrap()
                .span
                .range
                .start(),
            TextSize::new(module_alias_before_declaration.find("panic").unwrap() as u32)
        );
        assert_eq!(
            module_alias_first_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
                .count(),
            1,
            "the later duplicate declaration does not add a second shadow warning"
        );
        assert_eq!(
            module_alias_first_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
                .count(),
            1
        );

        let core_source = "use sai:core/option.{Option}\n";
        let core_fixture = Fixture::new_with_identity(core_source, "wasm32-core", "sai:core");
        let (core_scopes, core_paths) = core_fixture
            .collect_with_local_modules_and_paths(&[("option", "pub enum Option {}\n")]);
        let option_import = core_scopes.modules[ModuleId::ROOT.raw() as usize].imports[0].res;
        assert!(
            is_same_prelude_entity(
                "Option",
                option_import,
                "sai:core",
                &core_paths,
                &core_fixture.symbols
            )
            .unwrap(),
            "import path: {:?}",
            match option_import {
                Res::Def(_, def_id) => core_paths.resolve_def_id(def_id).unwrap(),
                Res::Local(_) | Res::PrimTy(_) | Res::Err | Res::TestOnly(_) => None,
            }
        );
        assert_eq!(
            core_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
                .count(),
            0
        );
        assert_eq!(
            core_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::RedundantImport)
                .count(),
            1
        );
        assert!(
            !core_scopes.modules[ModuleId::ROOT.raw() as usize]
                .scope
                .contains_key(&core_fixture.symbols.intern("Option").unwrap()),
            "a redundant prelude import leaves the existing prelude binding in place"
        );

        let core_reexport_source = "use sai:core/facade.{Option}\n";
        let core_reexport_fixture =
            Fixture::new_with_identity(core_reexport_source, "wasm32-core", "sai:core");
        let core_reexport_scopes = core_reexport_fixture.collect_with_local_modules(&[
            ("option", "pub enum Option {}\n"),
            ("facade", "pub use sai:core/option.{Option}\n"),
        ]);
        assert_eq!(
            core_reexport_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
                .count(),
            0
        );
        assert_eq!(
            core_reexport_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::RedundantImport)
                .count(),
            2,
            "the re-export and its later use keep the original prelude identity"
        );

        let wrong_core_path = "use sai:core/custom.{LocalOption as Option}\n";
        let wrong_core_fixture =
            Fixture::new_with_identity(wrong_core_path, "wasm32-core", "sai:core");
        let wrong_core_scopes = wrong_core_fixture
            .collect_with_local_modules(&[("custom", "pub enum LocalOption {}\n")]);
        assert_eq!(
            wrong_core_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ShadowsPrelude)
                .count(),
            1
        );
        assert_eq!(
            wrong_core_scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::RedundantImport)
                .count(),
            0
        );
    }

    #[test]
    fn collects_module_bindings_with_documented_definition_kinds_and_paths() {
        let fixture = Fixture::new(
            concat!(
                "fn run() {}\n",
                "type Record {}\n",
                "type Alias = I32\n",
                "type Refined = I32 where self > 0\n",
                "enum Choice {}\n",
                "distinct Meter = I32\n",
                "resource Handle {}\n",
                "trait Render {}\n",
                "const COUNT: I32 = 1\n",
                "extern \"wasm\" module \"env\" { fn read() }\n",
                "effect logging\n",
                "interface codec {}\n",
                "world app {}\n",
            ),
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect();
        let declared = &scopes.modules[0].declared;
        let root_module_path = paths
            .resolve(scopes.modules[0].module_def_id)
            .unwrap()
            .unwrap();
        assert!(root_module_path.data().is_empty());
        let expected = [
            ("run", DefKind::Fn),
            ("Record", DefKind::Struct),
            ("Alias", DefKind::Alias),
            ("Refined", DefKind::Refined),
            ("Choice", DefKind::Enum),
            ("Meter", DefKind::Distinct),
            ("Handle", DefKind::Resource),
            ("Render", DefKind::Trait),
            ("COUNT", DefKind::Const),
            ("read", DefKind::ExternFn),
            ("logging", DefKind::Effect),
            ("codec", DefKind::Interface),
            ("app", DefKind::World),
        ];
        assert_eq!(declared.len(), expected.len());
        for (name, kind) in expected {
            let symbol = fixture.symbols.intern(name).unwrap();
            let binding = declared.get(&symbol).expect("binding exists");
            let Res::Def(actual_kind, def_id) = binding.res else {
                panic!("expected definition binding");
            };
            assert_eq!(actual_kind, kind);
            assert_eq!(binding.origin, BindingOrigin::Decl);
            let path = paths.resolve_def_id(def_id).unwrap().unwrap();
            let last = &path.data()[path.data().len() - 1];
            let expected_symbol = fixture.symbols.intern(name).unwrap();
            let matches = match (last.data.clone(), kind) {
                (
                    DefPathData::ValueNs(actual),
                    DefKind::Fn | DefKind::Const | DefKind::ExternFn,
                )
                | (
                    DefPathData::TypeNs(actual),
                    DefKind::Struct
                    | DefKind::Alias
                    | DefKind::Refined
                    | DefKind::Enum
                    | DefKind::Distinct
                    | DefKind::Resource
                    | DefKind::Trait,
                )
                | (DefPathData::Effect(actual), DefKind::Effect)
                | (DefPathData::Interface(actual), DefKind::Interface)
                | (DefPathData::World(actual), DefKind::World) => actual == expected_symbol,
                _ => false,
            };
            assert!(matches, "unexpected DefPath component for `{name}`");
        }
        let read = declared
            .iter()
            .find(|(symbol, _)| text(&fixture.symbols, **symbol) == "read")
            .unwrap()
            .1;
        let Res::Def(_, read_id) = read.res else {
            unreachable!()
        };
        let read_path = paths.resolve_def_id(read_id).unwrap().unwrap();
        assert!(matches!(
            read_path.data().first().map(|entry| &entry.data),
            Some(DefPathData::ExternBlock {
                abi,
                module: Some(module)
            }) if text(&fixture.symbols, *abi) == "wasm"
                && text(&fixture.symbols, *module) == "env"
        ));
    }

    #[test]
    fn interned_module_definition_paths_follow_canonical_tree_paths() {
        let fixture = Fixture::new("", "wasm32-core");
        let ui = fixture.symbols.intern("ui").unwrap();
        let components = fixture.symbols.intern("components").unwrap();
        let paths =
            DefPathInterner::new(fixture.package, &fixture.packages, &fixture.symbols).unwrap();
        let module = intern_module_def_path(
            fixture.package,
            &[ui, components],
            &fixture.packages,
            &fixture.symbols,
            &paths,
        )
        .unwrap();
        let path = paths.resolve(module).unwrap().unwrap();
        assert_eq!(
            path.data(),
            &[
                DisambiguatedDefPathData {
                    data: DefPathData::Module(ui),
                    disambiguator: 0,
                },
                DisambiguatedDefPathData {
                    data: DefPathData::Module(components),
                    disambiguator: 0,
                },
            ]
        );
    }

    #[test]
    fn collects_export_names_and_reports_duplicates_at_the_later_name() {
        let source = concat!(
            "export fn first() {}\n",
            "@export_name(\"first\")\n",
            "export fn second() {}\n",
            "@export_name(\"first\")\n",
            "export fn third() {}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_core_module_build: true,
            ..Phase1BuildContext::default()
        });

        assert_eq!(scopes.exports.len(), 1);
        assert!(scopes.exports.contains_key("first"));
        let duplicates = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::DuplicateExportName)
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2);

        let first_name_offset =
            sai_vfs::TextSize::new(u32::try_from(source.find("first()").unwrap()).unwrap());
        let duplicate_offsets = [
            source.find("\"first\"").unwrap(),
            source.rfind("\"first\"").unwrap(),
        ];
        for (duplicate, expected_offset) in duplicates.iter().zip(duplicate_offsets) {
            let primary = duplicate.primary().expect("duplicate has a primary");
            let expected_offset = u32::try_from(expected_offset).unwrap();
            assert_eq!(
                primary.span.range.start(),
                sai_vfs::TextSize::new(expected_offset)
            );
            assert_eq!(
                primary.span.range.end(),
                sai_vfs::TextSize::new(expected_offset + "\"first\"".len() as u32)
            );
            assert!(matches!(
                duplicate.related().first(),
                Some(Related::DeclaredHere { location, what })
                    if what == "first export with this name"
                        && location.span.range.start() == first_name_offset
            ));
        }
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                diagnostic.code != Code::FeatureNotImplemented
                    || !matches!(
                        diagnostic.data.get("feature"),
                        Some(Value::String(feature)) if feature == "attribute @export_name"
                    )
            }),
            "valid @export_name must not keep the Stage 0 feature-gate diagnostic"
        );
    }

    #[test]
    fn reserves_memory_and_compares_explicit_names_by_utf8_bytes() {
        let source = concat!(
            "export fn memory() {}\n",
            "@export_name(\"memory\") export fn explicit_memory() {}\n",
            "@export_name(\"é\") export fn precomposed() {}\n",
            "@export_name(\"e\\u{301}\") export fn decomposed() {}\n",
            "export fn r#type() {}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_core_module_build: true,
            ..Phase1BuildContext::default()
        });
        assert!(scopes.exports.contains_key("memory"));
        assert!(scopes.exports.contains_key("é"));
        assert!(scopes.exports.contains_key("e\u{301}"));
        assert!(scopes.exports.contains_key("type"));
        assert!(!scopes.exports.contains_key("r#type"));
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::DuplicateExportName)
                .count(),
            2
        );
        for diagnostic in scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::DuplicateExportName)
        {
            assert!(
                diagnostic
                    .children()
                    .iter()
                    .any(|child| child.kind == ChildKind::Note
                        && child.message.contains("linear memory")),
                "reserved-memory diagnostic should explain the reserved name"
            );
        }
    }

    #[test]
    fn invalid_export_name_falls_back_to_the_normalized_function_name() {
        let source = "@export_name(\"\")\nexport fn same() {}\nexport fn same() {}\n";
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_core_module_build: true,
            ..Phase1BuildContext::default()
        });

        assert!(scopes.exports.contains_key("same"));
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::InvalidAttributeArgument)
        );
        let duplicate = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::DuplicateExportName)
            .expect("the later default name collides");
        assert_eq!(
            duplicate.primary().unwrap().span.range.start(),
            sai_vfs::TextSize::new(u32::try_from(source.rfind("same()").unwrap()).unwrap())
        );
    }

    #[test]
    fn export_name_reports_invalid_targets_instead_of_the_stage_gate() {
        let source = concat!(
            "@export_name(\"wire\")\n",
            "pub fn ordinary() {}\n",
            "@export_name(\"record-wire\")\n",
            "type Data {}\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_core_module_build: true,
            ..Phase1BuildContext::default()
        });

        assert!(scopes.exports.is_empty());
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::InvalidAttributeTarget)
                .count(),
            2
        );
        assert!(
            scopes.diagnostics.iter().all(|diagnostic| {
                diagnostic.code != Code::FeatureNotImplemented
                    || !matches!(
                        diagnostic.data.get("feature"),
                        Some(Value::String(feature)) if feature == "attribute @export_name"
                    )
            }),
            "Stage 1 target validation should replace the Stage 0 gate"
        );
    }

    #[test]
    fn test_build_validates_export_names_without_building_package_exports() {
        let fixture = Fixture::new(
            concat!(
                "@export_name(\"wire\")\n",
                "export fn first() {}\n",
                "@export_name(\"wire\")\n",
                "export fn second() {}\n",
                "@export_name(\"invalid-target\")\n",
                "fn ordinary() {}\n",
            ),
            "wasm32-wasi",
        );
        let (scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_package: false,
            is_root_core_module_build: false,
            is_test_build: true,
            analyzes_tests: false,
        });

        assert!(scopes.exports.is_empty());
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::DuplicateExportName)
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::InvalidAttributeTarget)
                .count(),
            1
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::FeatureNotImplemented
                || !matches!(
                    diagnostic.data.get("feature"),
                    Some(Value::String(feature)) if feature == "attribute @export_name"
                )
        }));
    }

    #[test]
    fn export_name_targets_are_validated_without_core_uniqueness_context() {
        let fixture = Fixture::new(
            concat!(
                "@export_name(\"wire\") export fn first() {}\n",
                "@export_name(\"wire\") export fn second() {}\n",
                "@export_name(\"invalid-target\") fn ordinary() {}\n",
            ),
            "wasm32-wasi",
        );
        let (scopes, _) = fixture.collect();

        assert!(scopes.exports.is_empty());
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::InvalidAttributeTarget)
                .count(),
            1
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::DuplicateExportName)
        );
        assert!(scopes.diagnostics.iter().all(|diagnostic| {
            diagnostic.code != Code::FeatureNotImplemented
                || !matches!(
                    diagnostic.data.get("feature"),
                    Some(Value::String(feature)) if feature == "attribute @export_name"
                )
        }));
    }

    #[test]
    fn export_name_collection_uses_target_filtered_items_and_explicit_build_context() {
        let fixture = Fixture::new(
            concat!(
                "@target(\"wasm64-core\")\n",
                "export fn shared() {}\n",
                "export fn shared() {}\n",
            ),
            "wasm32-core",
        );
        let (core_scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_core_module_build: true,
            ..Phase1BuildContext::default()
        });
        assert_eq!(core_scopes.exports.len(), 1);
        assert!(core_scopes.exports.contains_key("shared"));
        assert!(
            core_scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::DuplicateExportName)
        );

        let both_survive = Fixture::new(
            "export fn shared() {}\nexport fn shared() {}\n",
            "wasm32-core",
        );
        let (non_core_scopes, _) = both_survive.collect();
        assert!(non_core_scopes.exports.is_empty());
        assert!(
            non_core_scopes
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != Code::DuplicateExportName)
        );
    }

    #[test]
    fn export_duplicates_follow_canonical_module_path_before_source_offset() {
        let fixture = Fixture::new("export fn alpha() {}\nexport fn beta() {}\n", "wasm32-core");
        let (scopes, _) = fixture.collect_with_context(Phase1BuildContext {
            is_root_core_module_build: true,
            ..Phase1BuildContext::default()
        });
        let def_id = *scopes
            .exports
            .get("alpha")
            .expect("first exported definition");
        let input = FilteredModule {
            filtered: &fixture.filtered,
            ast_ids: &fixture.ast_ids,
            root: &fixture.parsed.root,
            source: &fixture.source,
            source_ref: SourceRef {
                path: "src/lib.sai".to_owned(),
                package: None,
                snapshot: None,
            },
        };
        let later_offset = u32::try_from(fixture.source.text().find("beta()").unwrap()).unwrap();
        let earlier_offset = u32::try_from(fixture.source.text().find("alpha()").unwrap()).unwrap();
        let candidate_with_path = |module_path: &str, offset: u32| {
            let range = TextRange::new(
                sai_vfs::TextSize::new(offset),
                sai_vfs::TextSize::new(offset + 5),
            )
            .expect("candidate span is valid");
            ExportCandidate {
                module_path: module_path.to_owned(),
                source_offset: offset,
                name: "shared".to_owned(),
                def_id,
                location: source_location(&input, range).expect("candidate location"),
            }
        };
        let mut diagnostics = Vec::new();
        collect_exports(
            vec![
                candidate_with_path("z", earlier_offset),
                candidate_with_path("a", later_offset),
            ],
            &fixture.snapshot,
            "acme:phase1",
            &mut diagnostics,
        )
        .expect("collect duplicate exports");

        assert_eq!(diagnostics.len(), 1);
        let primary = diagnostics[0].primary().expect("duplicate primary");
        assert_eq!(
            primary.span.range.start(),
            sai_vfs::TextSize::new(earlier_offset),
            "the later canonical module path is diagnosed despite its earlier source offset"
        );
        assert!(matches!(
            diagnostics[0].related().first(),
            Some(Related::DeclaredHere { location, .. })
                if location.span.range.start() == sai_vfs::TextSize::new(later_offset)
        ));
    }

    #[test]
    fn duplicate_binding_keeps_the_first_and_reports_both_name_locations() {
        let fixture = Fixture::new("fn same() {}\nfn same() {}\n", "wasm32-core");
        let (scopes, paths) = fixture.collect();
        let same = fixture.symbols.intern("same").unwrap();
        assert_eq!(scopes.function_owners.len(), 2);
        let owner_paths = scopes
            .function_owners
            .iter()
            .map(|descriptor| {
                paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            owner_paths
                .iter()
                .map(|path| path.data().last().unwrap().disambiguator)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(
            scopes
                .function_owners
                .iter()
                .map(|descriptor| descriptor.item_id)
                .collect::<Vec<_>>(),
            fixture
                .filtered
                .item_tree
                .items
                .iter()
                .filter(|entry| entry.kind == ItemTreeKind::Function)
                .map(|entry| entry.ast_id)
                .collect::<Vec<_>>()
        );
        assert!(scopes.function_owners.iter().all(|descriptor| {
            descriptor.file == fixture.file
                && ast::AstId::<ast::FnDecl>::from_erased(&fixture.ast_ids, descriptor.item_id)
                    .is_some()
        }));
        let binding = scopes.modules[0].declared.get(&same).unwrap();
        let Res::Def(_, first_id) = binding.res else {
            unreachable!()
        };
        let first_path = paths.resolve_def_id(first_id).unwrap().unwrap();
        assert_eq!(first_path.data().last().unwrap().disambiguator, 0);
        let duplicate = scopes
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == Code::DuplicateBinding)
            .expect("duplicate diagnostic");
        assert_eq!(duplicate.primary().unwrap().span.range.start().raw(), 16);
        assert!(matches!(
            duplicate.related().first(),
            Some(Related::DeclaredHere { location, .. })
                if location.span.range.start().raw() == 3
        ));
    }

    #[test]
    fn function_owner_descriptors_follow_module_order_and_file_identity() {
        let fixture = Fixture::new("fn root() {}\n", "wasm32-core");
        let (scopes, paths) =
            fixture.collect_with_local_modules_and_paths(&[("api", "fn nested() {}\n")]);
        let api = fixture.symbols.intern("api").unwrap();
        let root_name = fixture.symbols.intern("root").unwrap();
        let nested_name = fixture.symbols.intern("nested").unwrap();

        assert_eq!(
            scopes
                .function_owners
                .iter()
                .map(|descriptor| descriptor.file)
                .collect::<Vec<_>>(),
            [fixture.file, FileId::new(42)]
        );
        let owner_paths = scopes
            .function_owners
            .iter()
            .map(|descriptor| {
                paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            owner_paths[0].data(),
            &[DisambiguatedDefPathData {
                data: DefPathData::ValueNs(root_name),
                disambiguator: 0,
            }]
        );
        assert_eq!(
            owner_paths[1].data(),
            &[
                DisambiguatedDefPathData {
                    data: DefPathData::Module(api),
                    disambiguator: 0,
                },
                DisambiguatedDefPathData {
                    data: DefPathData::ValueNs(nested_name),
                    disambiguator: 0,
                },
            ]
        );
    }

    #[test]
    fn top_level_owner_descriptors_preserve_order_identity_and_target_filtering() {
        let source = concat!(
            "@target(\"wasm64-core\")\n",
            "fn filtered() {}\n",
            "fn same() {}\n",
            "fn same() {}\n",
            "type Record {}\n",
            "invariant Account { fn() { true } }\n",
        );
        let fixture = Fixture::new(source, "wasm32-core");
        let (scopes, paths) = fixture.collect();
        let descriptors = &scopes.top_level_owners;
        let hidden_name = fixture.symbols.intern("filtered").unwrap();
        let unfiltered_tree = ItemTree::collect(
            fixture.file,
            fixture.source.text(),
            &fixture.parsed.root,
            &fixture.ast_ids,
            &fixture.symbols,
        )
        .expect("unfiltered item tree collects");

        assert_eq!(
            descriptors
                .iter()
                .map(|descriptor| descriptor.kind)
                .collect::<Vec<_>>(),
            [
                TopLevelOwnerKind::Function,
                TopLevelOwnerKind::Function,
                TopLevelOwnerKind::Struct,
                TopLevelOwnerKind::Invariant,
            ]
        );
        assert!(
            descriptors
                .iter()
                .all(|descriptor| descriptor.file == fixture.file),
            "each AST ID is paired with the module file that owns it"
        );
        assert!(
            descriptors.iter().all(|descriptor| {
                fixture
                    .filtered
                    .item_tree
                    .items
                    .iter()
                    .any(|entry| entry.ast_id == descriptor.item_id)
            }),
            "every descriptor points to a target-filtered item in its file"
        );
        let filtered_item = unfiltered_tree
            .items
            .iter()
            .find(|entry| entry.name == hidden_name)
            .expect("unfiltered tree includes the target-filtered declaration");
        assert!(
            !descriptors
                .iter()
                .any(|descriptor| descriptor.item_id == filtered_item.ast_id),
            "a target-filtered declaration has no owner descriptor"
        );
        let duplicate_disambiguators = descriptors
            .iter()
            .take(2)
            .map(|descriptor| {
                paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap()
                    .data()
                    .last()
                    .unwrap()
                    .disambiguator
            })
            .collect::<Vec<_>>();
        assert_eq!(duplicate_disambiguators, [0, 1]);
    }

    #[test]
    fn top_level_owner_descriptors_keep_recovery_name_identity() {
        let mut fixture = Fixture::new("fn named() {}\n", "wasm32-core");
        fixture.filtered.item_tree.items[0].name = Symbol::ERROR;
        let (scopes, paths) = fixture.collect();
        let [descriptor] = scopes.top_level_owners.as_slice() else {
            panic!("the recovery-named function keeps one owner descriptor");
        };
        assert_eq!(descriptor.kind, TopLevelOwnerKind::Function);
        assert_eq!(descriptor.file, fixture.file);
        let path = paths
            .resolve_def_id(descriptor.owner.def_id.to_def_id())
            .unwrap()
            .unwrap();
        assert_eq!(
            path.data().last().unwrap().data,
            DefPathData::ValueNs(Symbol::ERROR)
        );
    }

    #[test]
    fn extern_block_owner_descriptor_matches_lowering_when_abi_is_missing() {
        let fixture = Fixture::new_with_parse_recovery(
            "extern { fn f() }\n",
            "wasm32-core",
            "acme:phase1#0.1",
            true,
        );
        let (scopes, paths) = fixture.collect();
        let descriptor = scopes
            .top_level_owners
            .iter()
            .find(|descriptor| descriptor.kind == TopLevelOwnerKind::ExternBlock)
            .expect("extern block has a top-level owner descriptor");
        let expected_path = paths
            .resolve_def_id(descriptor.owner.def_id.to_def_id())
            .unwrap()
            .unwrap();
        assert!(matches!(
            expected_path.data().last().unwrap().data,
            DefPathData::ExternBlock { abi, module: None }
                if abi == fixture.symbols.intern("").unwrap()
        ));

        let arena = sai_hir::arena::HirArena::new();
        let context = sai_hir::lower::HirLoweringContext::new(
            &fixture.ast_ids,
            &fixture.snapshot,
            &fixture.parsed.root,
            &arena,
            &fixture.symbols,
            &paths,
        );
        sai_hir::lower::lower_extern_block_owner(
            descriptor.owner,
            &expected_path,
            &fixture.filtered.item_tree,
            descriptor.item_id,
            &context,
        )
        .expect("Phase 1's recovered ABI identity matches HIR lowering");
    }

    #[test]
    fn invariant_owner_descriptors_follow_module_and_source_order() {
        let fixture = Fixture::new(
            "invariant Root { true }\ninvariant Root { false }\n",
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect_with_local_modules_and_paths(&[(
            "api",
            "invariant Nested { true }\ninvariant Nested { false }\n",
        )]);
        let api = fixture.symbols.intern("api").unwrap();
        let root_name = fixture.symbols.intern("Root").unwrap();
        let nested_name = fixture.symbols.intern("Nested").unwrap();

        assert_eq!(
            scopes
                .invariant_owners
                .iter()
                .map(|descriptor| descriptor.file)
                .collect::<Vec<_>>(),
            [fixture.file, fixture.file, FileId::new(42), FileId::new(42),]
        );
        assert!(scopes.invariant_owners[..2].iter().all(|descriptor| {
            ast::AstId::<ast::InvariantDecl>::from_erased(&fixture.ast_ids, descriptor.item_id)
                .is_some()
        }));
        let owner_paths = scopes
            .invariant_owners
            .iter()
            .map(|descriptor| {
                paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            owner_paths
                .iter()
                .map(|path| path.data())
                .collect::<Vec<_>>(),
            [
                &[DisambiguatedDefPathData {
                    data: DefPathData::Invariant(root_name),
                    disambiguator: 0,
                }][..],
                &[DisambiguatedDefPathData {
                    data: DefPathData::Invariant(root_name),
                    disambiguator: 1,
                }][..],
                &[
                    DisambiguatedDefPathData {
                        data: DefPathData::Module(api),
                        disambiguator: 0,
                    },
                    DisambiguatedDefPathData {
                        data: DefPathData::Invariant(nested_name),
                        disambiguator: 0,
                    },
                ][..],
                &[
                    DisambiguatedDefPathData {
                        data: DefPathData::Module(api),
                        disambiguator: 0,
                    },
                    DisambiguatedDefPathData {
                        data: DefPathData::Invariant(nested_name),
                        disambiguator: 1,
                    },
                ][..],
            ]
        );
    }

    #[test]
    fn invariant_owner_descriptors_preserve_target_filtering_and_recovery_names() {
        let fixture = Fixture::new(
            concat!(
                "@target(\"wasm64-core\")\n",
                "invariant Filtered { true }\n",
                "invariant Retained { true }\n",
            ),
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect();
        let retained = fixture.symbols.intern("Retained").unwrap();
        assert_eq!(scopes.invariant_owners.len(), 1);
        assert_eq!(
            scopes.invariant_owners[0].item_id,
            fixture
                .filtered
                .item_tree
                .items
                .iter()
                .find(|entry| entry.kind == ItemTreeKind::Invariant)
                .unwrap()
                .ast_id
        );
        assert_eq!(
            paths
                .resolve_def_id(scopes.invariant_owners[0].owner.def_id.to_def_id())
                .unwrap()
                .unwrap()
                .data()
                .last(),
            Some(&DisambiguatedDefPathData {
                data: DefPathData::Invariant(retained),
                disambiguator: 0,
            })
        );

        let mut recovery_fixture = Fixture::new(
            "invariant First { true }\ninvariant Second { false }\n",
            "wasm32-core",
        );
        for entry in &mut recovery_fixture.filtered.item_tree.items {
            if entry.kind == ItemTreeKind::Invariant {
                entry.name = Symbol::ERROR;
            }
        }
        let (recovery_scopes, recovery_paths) = recovery_fixture.collect();
        assert_eq!(
            recovery_scopes.invariant_owners.len(),
            2,
            "poison-named owners remain addressable for HIR lowering"
        );
        let recovery_paths = recovery_scopes
            .invariant_owners
            .iter()
            .map(|descriptor| {
                recovery_paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            recovery_paths
                .iter()
                .map(|path| path.data().last().unwrap())
                .collect::<Vec<_>>(),
            [
                &DisambiguatedDefPathData {
                    data: DefPathData::Invariant(Symbol::ERROR),
                    disambiguator: 0,
                },
                &DisambiguatedDefPathData {
                    data: DefPathData::Invariant(Symbol::ERROR),
                    disambiguator: 1,
                },
            ]
        );
    }

    #[test]
    fn refinement_predicate_owners_follow_module_order_and_type_disambiguators() {
        let fixture = Fixture::new(
            concat!(
                "type Shared = I32\n",
                "type Shared = I32 where self > 0\n",
                "distinct Shared = U8 where self > 0\n",
                "distinct Plain = U8\n",
            ),
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect_with_local_modules_and_paths(&[(
            "api",
            "type Nested = I32 where self > 0\ndistinct Nested = U8 where self > 0\n",
        )]);
        let shared = fixture.symbols.intern("Shared").unwrap();
        let nested = fixture.symbols.intern("Nested").unwrap();
        let api = fixture.symbols.intern("api").unwrap();

        assert_eq!(
            scopes
                .refinement_predicate_owners
                .iter()
                .map(|descriptor| (descriptor.file, descriptor.kind))
                .collect::<Vec<_>>(),
            [
                (fixture.file, RefinementPredicateOwnerKind::Refined),
                (fixture.file, RefinementPredicateOwnerKind::Distinct),
                (FileId::new(42), RefinementPredicateOwnerKind::Refined),
                (FileId::new(42), RefinementPredicateOwnerKind::Distinct),
            ]
        );
        assert!(
            ast::AstId::<ast::TypeDecl>::from_erased(
                &fixture.ast_ids,
                scopes.refinement_predicate_owners[0].item_id
            )
            .is_some()
        );
        assert!(
            ast::AstId::<ast::DistinctDecl>::from_erased(
                &fixture.ast_ids,
                scopes.refinement_predicate_owners[1].item_id
            )
            .is_some()
        );
        let owner_paths = scopes
            .refinement_predicate_owners
            .iter()
            .map(|descriptor| {
                paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            owner_paths
                .iter()
                .map(|path| path.data())
                .collect::<Vec<_>>(),
            [
                &[DisambiguatedDefPathData {
                    data: DefPathData::TypeNs(shared),
                    disambiguator: 1,
                }][..],
                &[DisambiguatedDefPathData {
                    data: DefPathData::TypeNs(shared),
                    disambiguator: 2,
                }][..],
                &[
                    DisambiguatedDefPathData {
                        data: DefPathData::Module(api),
                        disambiguator: 0,
                    },
                    DisambiguatedDefPathData {
                        data: DefPathData::TypeNs(nested),
                        disambiguator: 0,
                    },
                ][..],
                &[
                    DisambiguatedDefPathData {
                        data: DefPathData::Module(api),
                        disambiguator: 0,
                    },
                    DisambiguatedDefPathData {
                        data: DefPathData::TypeNs(nested),
                        disambiguator: 1,
                    },
                ][..],
            ]
        );
    }

    #[test]
    fn refinement_predicate_owners_filter_targets_and_keep_recovery_names() {
        let fixture = Fixture::new(
            concat!(
                "@target(\"wasm64-core\")\n",
                "type Filtered = I32 where self > 0\n",
                "type Retained = I32 where self > 0\n",
                "distinct Plain = U8\n",
            ),
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect();
        let retained = fixture.symbols.intern("Retained").unwrap();
        assert_eq!(scopes.refinement_predicate_owners.len(), 1);
        assert_eq!(
            paths
                .resolve_def_id(
                    scopes.refinement_predicate_owners[0]
                        .owner
                        .def_id
                        .to_def_id()
                )
                .unwrap()
                .unwrap()
                .data()
                .last(),
            Some(&DisambiguatedDefPathData {
                data: DefPathData::TypeNs(retained),
                disambiguator: 0,
            })
        );

        let mut recovery_fixture = Fixture::new(
            "type First = I32 where self > 0\ndistinct Second = U8 where self > 0\n",
            "wasm32-core",
        );
        for entry in &mut recovery_fixture.filtered.item_tree.items {
            if matches!(entry.kind, ItemTreeKind::Refined | ItemTreeKind::Distinct) {
                entry.name = Symbol::ERROR;
            }
        }
        let (recovery_scopes, recovery_paths) = recovery_fixture.collect();
        assert_eq!(recovery_scopes.refinement_predicate_owners.len(), 2);
        assert_eq!(
            recovery_scopes
                .refinement_predicate_owners
                .iter()
                .map(|descriptor| {
                    (
                        descriptor.kind,
                        recovery_paths
                            .resolve_def_id(descriptor.owner.def_id.to_def_id())
                            .unwrap()
                            .unwrap()
                            .data()
                            .last()
                            .unwrap()
                            .clone(),
                    )
                })
                .collect::<Vec<_>>(),
            [
                (
                    RefinementPredicateOwnerKind::Refined,
                    DisambiguatedDefPathData {
                        data: DefPathData::TypeNs(Symbol::ERROR),
                        disambiguator: 0,
                    },
                ),
                (
                    RefinementPredicateOwnerKind::Distinct,
                    DisambiguatedDefPathData {
                        data: DefPathData::TypeNs(Symbol::ERROR),
                        disambiguator: 1,
                    },
                ),
            ]
        );
    }

    #[test]
    fn target_filtering_removes_duplicate_before_phase_one_binding() {
        let fixture = Fixture::new(
            "@target(\"wasm64-core\")\nfn choose() {}\nfn choose() {}\n",
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect();
        let choose = fixture.symbols.intern("choose").unwrap();
        assert_eq!(
            scopes.function_owners.len(),
            1,
            "the target-filtered declaration must not become a function owner"
        );
        let surviving_owner = scopes.function_owners[0];
        assert_eq!(surviving_owner.file, fixture.file);
        assert!(
            ast::AstId::<ast::FnDecl>::from_erased(&fixture.ast_ids, surviving_owner.item_id)
                .is_some(),
            "the descriptor's erased ID must resolve in its containing file"
        );
        let binding = scopes.modules[0]
            .declared
            .get(&choose)
            .expect("surviving declaration is bound");
        let Res::Def(_, def_id) = binding.res else {
            unreachable!()
        };
        assert_eq!(surviving_owner.owner.def_id.to_def_id(), def_id);
        assert_eq!(
            paths
                .resolve_def_id(def_id)
                .unwrap()
                .unwrap()
                .data()
                .last()
                .unwrap()
                .disambiguator,
            0
        );
        assert!(
            !scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::DuplicateBinding),
            "{:?}",
            scopes.diagnostics
        );
    }

    #[test]
    fn invalid_extern_function_target_is_kept_before_duplicate_checks() {
        let fixture = Fixture::new(
            concat!(
                "extern \"wasm\" module \"env\" {\n",
                "  @target(\"wasm64-core\")\n",
                "  fn read()\n",
                "  fn read()\n",
                "}\n",
            ),
            "wasm32-core",
        );
        let (scopes, paths) = fixture.collect();
        let read = fixture.symbols.intern("read").unwrap();
        let binding = scopes.modules[0]
            .declared
            .get(&read)
            .expect("surviving extern function is bound");
        let Res::Def(DefKind::ExternFn, def_id) = binding.res else {
            panic!("expected extern function binding");
        };
        let path = paths.resolve_def_id(def_id).unwrap().unwrap();
        assert_eq!(path.data().last().unwrap().disambiguator, 0);
        assert_eq!(scopes.extern_function_owners.len(), 2);
        let descriptor = scopes.extern_function_owners[0];
        let block_entry = &fixture.filtered.item_tree.items[0];
        let child_entry = &block_entry.children[0];
        assert_eq!(descriptor.file, fixture.file);
        assert_eq!(descriptor.block_item_id, block_entry.ast_id);
        assert_eq!(descriptor.item_id, child_entry.ast_id);
        assert_eq!(
            scopes
                .extern_function_owners
                .iter()
                .map(|descriptor| descriptor.item_id)
                .collect::<Vec<_>>(),
            block_entry
                .children
                .iter()
                .map(|child| child.ast_id)
                .collect::<Vec<_>>(),
            "diagnosed extern child attributes preserve recoverable owners"
        );
        assert_eq!(
            paths
                .resolve_def_id(descriptor.block_owner.def_id.to_def_id())
                .unwrap()
                .unwrap()
                .data()
                .last()
                .unwrap()
                .data,
            DefPathData::ExternBlock {
                abi: fixture.symbols.intern("wasm").unwrap(),
                module: Some(fixture.symbols.intern("env").unwrap()),
            }
        );
        let block_path = paths
            .resolve_def_id(descriptor.block_owner.def_id.to_def_id())
            .unwrap()
            .unwrap();
        let owner_path = paths
            .resolve_def_id(descriptor.owner.def_id.to_def_id())
            .unwrap()
            .unwrap();
        assert_eq!(
            &owner_path.data()[..block_path.data().len()],
            block_path.data()
        );
        assert_eq!(
            owner_path.data().last().unwrap().data,
            DefPathData::ValueNs(read)
        );
        assert!(
            scopes
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == Code::DuplicateBinding)
        );
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            [Code::InvalidAttributeTarget, Code::DuplicateBinding]
        );
    }

    #[test]
    fn diagnosed_extern_visibility_marker_does_not_make_the_binding_public() {
        let text = "extern \"wasm\" module \"env\" { pub fn read() }\n";
        let packages = PackageInterner::new();
        let package = packages.intern("acme:phase1").unwrap();
        let file = FileId::new(41);
        let source = SourceFile::new(file, text, false).unwrap();
        let snapshot = WorkspaceSnapshot::new([SnapshotFile::new(
            Arc::new(source.clone()),
            "src/lib.sai",
            None,
            None,
        )])
        .unwrap();
        let parsed = sai_syntax::parse(&snapshot, file).unwrap();
        assert_eq!(parsed.errors.len(), 1);
        assert_eq!(parsed.errors[0].code, Code::ExpectedToken);
        let ast_ids = ast::AstIdMap::new(file, &parsed.root).unwrap();
        let symbols = Interner::new();
        let target_cfg = TargetCfg::new("wasm32-core", std::iter::empty::<&str>()).unwrap();
        let filtered = ItemTree::collect_for_target(
            file,
            text,
            &parsed.root,
            &ast_ids,
            &symbols,
            &snapshot,
            &target_cfg,
        )
        .unwrap();
        let mut fixture = Fixture {
            package,
            packages,
            symbols,
            file,
            snapshot,
            source,
            parsed,
            ast_ids,
            filtered,
            target_cfg,
        };
        let read = fixture.symbols.intern("read").unwrap();
        assert_eq!(
            fixture.filtered.item_tree.items[0].children[0].vis,
            Visibility::Private
        );
        // Exercise the collector's effective-visibility rule even if a
        // retained or future ItemTree stores the diagnosed marker as `Pub`.
        fixture.filtered.item_tree.items[0].children[0].vis = Visibility::Pub;
        let (scopes, _) = fixture.collect();
        assert_eq!(
            scopes.modules[0].declared.get(&read).unwrap().visibility,
            Visibility::Private
        );
    }

    #[test]
    fn diagnostics_are_sorted_by_source_path_then_offset() {
        struct ModuleInput {
            source: SourceFile,
            parsed: Parse,
            ast_ids: ast::AstIdMap,
            filtered: TargetFilterResult,
            path: String,
        }

        let specs = [
            (FileId::new(61), "src/lib.sai", "fn root() {}\n"),
            (
                FileId::new(62),
                "src/a/b.sai",
                "fn nested() {}\nfn nested() {}\nexport fn shared() {}\n",
            ),
            (
                FileId::new(63),
                "src/a.sai",
                "fn sibling() {}\nfn sibling() {}\nexport fn shared() {}\n",
            ),
        ];
        let sources = specs
            .iter()
            .map(|(file, _, text)| SourceFile::new(*file, *text, false).expect("source is valid"))
            .collect::<Vec<_>>();
        let snapshot =
            WorkspaceSnapshot::new(specs.iter().zip(&sources).map(|((_, path, _), source)| {
                SnapshotFile::new(Arc::new(source.clone()), *path, None, None)
            }))
            .expect("snapshot is valid");
        let packages = PackageInterner::new();
        let package = packages.intern("acme:phase1").unwrap();
        let symbols = Interner::new();
        let module_a = symbols.intern("a").unwrap();
        let module_b = symbols.intern("b").unwrap();
        let target_cfg = TargetCfg::new("wasm32-core", std::iter::empty::<&str>()).unwrap();
        let modules = specs
            .iter()
            .zip(&sources)
            .map(|((file, path, text), source)| {
                let parsed = sai_syntax::parse(&snapshot, *file).expect("source parses");
                assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
                let ast_ids = ast::AstIdMap::new(*file, &parsed.root).unwrap();
                let filtered = ItemTree::collect_for_target(
                    *file,
                    text,
                    &parsed.root,
                    &ast_ids,
                    &symbols,
                    &snapshot,
                    &target_cfg,
                )
                .expect("item tree collects");
                ModuleInput {
                    source: source.clone(),
                    parsed,
                    ast_ids,
                    filtered,
                    path: (*path).to_owned(),
                }
            })
            .collect::<Vec<_>>();
        let module_tree = ModuleTree {
            package,
            modules: vec![
                ModuleData {
                    path: Vec::new(),
                    file: specs[0].0,
                    parent_dir: None,
                    children: BTreeMap::new(),
                },
                // File traversal can visit the directory module before its
                // sibling source file, while diagnostics use path byte order.
                ModuleData {
                    path: vec![module_a, module_b],
                    file: specs[1].0,
                    parent_dir: Some(super::super::ModuleId::ROOT),
                    children: BTreeMap::new(),
                },
                ModuleData {
                    path: vec![module_a],
                    file: specs[2].0,
                    parent_dir: Some(super::super::ModuleId::ROOT),
                    children: BTreeMap::new(),
                },
            ],
            namespaces: Vec::new(),
            diagnostics: Vec::new(),
        };
        let paths = DefPathInterner::new(package, &packages, &symbols).unwrap();
        let inputs = modules
            .iter()
            .enumerate()
            .map(|(index, module)| {
                (
                    super::super::ModuleId::from_raw(index as u32),
                    FilteredModule {
                        filtered: &module.filtered,
                        ast_ids: &module.ast_ids,
                        root: &module.parsed.root,
                        source: &module.source,
                        source_ref: SourceRef {
                            path: module.path.clone(),
                            package: None,
                            snapshot: None,
                        },
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let scopes = collect_phase1(
            &module_tree,
            &inputs,
            Phase1CollectionConfig {
                snapshot: &snapshot,
                target_cfg: &target_cfg,
                build_context: Phase1BuildContext {
                    is_root_core_module_build: true,
                    ..Phase1BuildContext::default()
                },
            },
            &packages,
            &symbols,
            &paths,
        )
        .unwrap();
        let duplicates = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::DuplicateBinding)
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2);
        assert_eq!(duplicates[0].primary().unwrap().file.path, "src/a.sai");
        assert_eq!(duplicates[1].primary().unwrap().file.path, "src/a/b.sai");
        let export_duplicates = scopes
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == Code::DuplicateExportName)
            .collect::<Vec<_>>();
        assert_eq!(export_duplicates.len(), 1);
        assert_eq!(
            export_duplicates[0].primary().unwrap().file.path,
            "src/a/b.sai"
        );
        assert!(matches!(
            export_duplicates[0].related().first(),
            Some(Related::DeclaredHere { location, .. })
                if location.file.path == "src/a.sai"
        ));
    }

    #[test]
    fn reserved_type_names_and_error_symbols_are_not_bound() {
        let fixture = Fixture::new("type I32 {}\ntype Send {}\nfn valid() {}\n", "wasm32-core");
        let (scopes, _) = fixture.collect();
        let declared = &scopes.modules[0].declared;
        assert!(!declared.contains_key(&fixture.symbols.intern("I32").unwrap()));
        assert!(!declared.contains_key(&fixture.symbols.intern("Send").unwrap()));
        assert!(declared.contains_key(&fixture.symbols.intern("valid").unwrap()));
        assert_eq!(
            scopes
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == Code::ReservedTypeName)
                .count(),
            2
        );
    }

    #[test]
    fn validates_test_names_and_detects_duplicates_across_tests_and_properties() {
        let fixture = Fixture::new(
            concat!(
                "test \"\" {}\n",
                "test \"bad\\u{7f}\" {}\n",
                "test \"shared\" {}\n",
                "property \"shared\"() {}\n",
            ),
            "wasm32-core",
        );
        let (scopes, _) = fixture.collect();
        let codes = scopes
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            [
                Code::InvalidTestName,
                Code::InvalidTestName,
                Code::DuplicateTestName
            ]
        );
        assert!(matches!(
            scopes.diagnostics[2].related().first(),
            Some(Related::DeclaredHere { .. })
        ));
    }

    #[test]
    fn error_named_declarations_are_collected_without_a_binding() {
        let mut fixture = Fixture::new(
            "fn first() {}\nfn second() {}\nfn good() {}\n",
            "wasm32-core",
        );
        fixture.filtered.item_tree.items[0].name = Symbol::ERROR;
        fixture.filtered.item_tree.items[1].name = Symbol::ERROR;
        let (scopes, paths) = fixture.collect();
        assert_eq!(scopes.modules[0].declared.len(), 1);
        assert_eq!(scopes.function_owners.len(), 3);
        assert_eq!(paths.len().unwrap(), 4);
        assert!(
            scopes.modules[0]
                .declared
                .contains_key(&fixture.symbols.intern("good").unwrap())
        );
        assert!(!scopes.modules[0].declared.contains_key(&Symbol::ERROR));

        let owner_components = scopes
            .function_owners
            .iter()
            .map(|descriptor| {
                let path = paths
                    .resolve_def_id(descriptor.owner.def_id.to_def_id())
                    .unwrap()
                    .unwrap();
                let component = path.data().last().unwrap();
                (component.data.clone(), component.disambiguator)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            owner_components,
            [
                (DefPathData::ValueNs(Symbol::ERROR), 0),
                (DefPathData::ValueNs(Symbol::ERROR), 1),
                (
                    DefPathData::ValueNs(fixture.symbols.intern("good").unwrap()),
                    0
                ),
            ]
        );
        assert!(scopes.function_owners.iter().all(|descriptor| {
            descriptor.file == fixture.file
                && ast::AstId::<ast::FnDecl>::from_erased(&fixture.ast_ids, descriptor.item_id)
                    .is_some()
        }));

        for disambiguator in 0..=1 {
            let missing_name_path = DefPath::new(
                fixture.package,
                vec![DisambiguatedDefPathData {
                    data: DefPathData::ValueNs(Symbol::ERROR),
                    disambiguator,
                }],
                &fixture.packages,
                &fixture.symbols,
            )
            .unwrap();
            assert_path_already_interned(&paths, missing_name_path);
        }
        let good_path = DefPath::new(
            fixture.package,
            vec![DisambiguatedDefPathData {
                data: DefPathData::ValueNs(fixture.symbols.intern("good").unwrap()),
                disambiguator: 0,
            }],
            &fixture.packages,
            &fixture.symbols,
        )
        .unwrap();
        assert_path_already_interned(&paths, good_path);
    }

    #[test]
    fn error_named_extern_functions_keep_def_paths_but_do_not_bind() {
        let mut fixture = Fixture::new(
            "extern \"wasm\" module \"env\" {\nfn first()\nfn second()\n}\n",
            "wasm32-core",
        );
        for child in &mut fixture.filtered.item_tree.items[0].children {
            child.name = Symbol::ERROR;
        }
        let (scopes, paths) = fixture.collect();
        assert!(scopes.modules[0].declared.is_empty());
        assert_eq!(paths.len().unwrap(), 4);
        assert_eq!(scopes.extern_function_owners.len(), 2);
        assert!(
            scopes
                .extern_function_owners
                .iter()
                .all(|descriptor| descriptor.file == fixture.file
                    && descriptor.block_item_id == fixture.filtered.item_tree.items[0].ast_id)
        );
        assert_eq!(
            scopes
                .extern_function_owners
                .iter()
                .map(|descriptor| descriptor.item_id)
                .collect::<Vec<_>>(),
            fixture.filtered.item_tree.items[0]
                .children
                .iter()
                .map(|child| child.ast_id)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            scopes.extern_function_owners[0].block_owner,
            scopes.extern_function_owners[1].block_owner
        );

        let block_data = DefPathData::ExternBlock {
            abi: fixture.symbols.intern("wasm").unwrap(),
            module: Some(fixture.symbols.intern("env").unwrap()),
        };
        let block_component = DisambiguatedDefPathData {
            data: block_data,
            disambiguator: 0,
        };
        let block_path = DefPath::new(
            fixture.package,
            vec![block_component.clone()],
            &fixture.packages,
            &fixture.symbols,
        )
        .unwrap();
        assert_path_already_interned(&paths, block_path);
        for disambiguator in 0..=1 {
            let child_path = DefPath::new(
                fixture.package,
                vec![
                    block_component.clone(),
                    DisambiguatedDefPathData {
                        data: DefPathData::ValueNs(Symbol::ERROR),
                        disambiguator,
                    },
                ],
                &fixture.packages,
                &fixture.symbols,
            )
            .unwrap();
            assert_path_already_interned(&paths, child_path);
        }
    }

    #[test]
    fn error_symbol_test_and_property_entries_keep_recoverable_literal_paths() {
        let mut fixture = Fixture::new(
            "test \"recoverable test\" {}\nproperty \"recoverable property\"() {}\n",
            "wasm32-core",
        );
        for entry in &mut fixture.filtered.item_tree.items {
            entry.name = Symbol::ERROR;
        }
        let (scopes, paths) = fixture.collect();
        assert!(scopes.modules[0].declared.is_empty());
        assert_eq!(paths.len().unwrap(), 3);
        for component in [
            DefPathData::Test(Arc::from("recoverable test")),
            DefPathData::Property(Arc::from("recoverable property")),
        ] {
            let path = DefPath::new(
                fixture.package,
                vec![DisambiguatedDefPathData {
                    data: component,
                    disambiguator: 0,
                }],
                &fixture.packages,
                &fixture.symbols,
            )
            .unwrap();
            assert_path_already_interned(&paths, path);
        }
    }

    #[test]
    fn test_and_property_without_a_string_token_get_no_fabricated_def_path() {
        let text = "test {}\n";
        let packages = PackageInterner::new();
        let package = packages.intern("acme:phase1").unwrap();
        let file = FileId::new(41);
        let source = SourceFile::new(file, text, false).unwrap();
        let snapshot = WorkspaceSnapshot::new([SnapshotFile::new(
            Arc::new(source.clone()),
            "src/lib.sai",
            None,
            None,
        )])
        .unwrap();
        let parsed = sai_syntax::parse(&snapshot, file).unwrap();
        let ast_ids = ast::AstIdMap::new(file, &parsed.root).unwrap();
        let symbols = Interner::new();
        let target_cfg = TargetCfg::new("wasm32-core", std::iter::empty::<&str>()).unwrap();
        let filtered = ItemTree::collect_for_target(
            file,
            text,
            &parsed.root,
            &ast_ids,
            &symbols,
            &snapshot,
            &target_cfg,
        )
        .unwrap();
        let fixture = Fixture {
            package,
            packages,
            symbols,
            file,
            snapshot,
            source,
            parsed,
            ast_ids,
            filtered,
            target_cfg,
        };
        let (scopes, paths) = fixture.collect();
        assert!(scopes.modules[0].declared.is_empty());
        assert_eq!(paths.len().unwrap(), 1);
    }

    #[test]
    fn rejects_source_text_stale_against_the_ast_snapshot() {
        let fixture = Fixture::new("fn valid() {}\n", "wasm32-core");
        let stale_source =
            SourceFile::new(fixture.file, "fn shifted() {}\n", false).expect("source is valid");
        let tree = ModuleTree {
            package: fixture.package,
            modules: vec![ModuleData {
                path: Vec::new(),
                file: fixture.file,
                parent_dir: None,
                children: BTreeMap::new(),
            }],
            namespaces: Vec::new(),
            diagnostics: Vec::new(),
        };
        let paths = DefPathInterner::new(fixture.package, &fixture.packages, &fixture.symbols)
            .expect("definition path interner");
        let inputs = BTreeMap::from([(
            super::super::ModuleId::ROOT,
            FilteredModule {
                filtered: &fixture.filtered,
                ast_ids: &fixture.ast_ids,
                root: &fixture.parsed.root,
                source: &stale_source,
                source_ref: SourceRef {
                    path: "src/lib.sai".to_owned(),
                    package: None,
                    snapshot: None,
                },
            },
        )]);
        assert!(matches!(
            collect_phase1(
                &tree,
                &inputs,
                Phase1CollectionConfig {
                    snapshot: &fixture.snapshot,
                    target_cfg: &fixture.target_cfg,
                    build_context: Phase1BuildContext::default(),
                },
                &fixture.packages,
                &fixture.symbols,
                &paths
            ),
            Err(PackageScopesError::InvalidModuleInput(
                super::super::ModuleId::ROOT
            ))
        ));
    }

    #[test]
    fn rejects_a_def_path_interner_for_another_package_even_when_empty() {
        let packages = PackageInterner::new();
        let package = packages.intern("acme:phase1").unwrap();
        let foreign_package = packages.intern("acme:other").unwrap();
        let symbols = Interner::new();
        let paths = DefPathInterner::new(foreign_package, &packages, &symbols).unwrap();
        let tree = ModuleTree {
            package,
            modules: Vec::new(),
            namespaces: Vec::new(),
            diagnostics: Vec::new(),
        };
        let inputs = BTreeMap::new();
        let target_cfg = TargetCfg::new("wasm32-core", std::iter::empty::<&str>()).unwrap();
        let source = Arc::new(SourceFile::new(FileId::new(0), "", false).unwrap());
        let snapshot =
            WorkspaceSnapshot::new([SnapshotFile::new(source, "src/lib.sai", None, None)]).unwrap();
        assert!(matches!(
            collect_phase1(
                &tree,
                &inputs,
                Phase1CollectionConfig {
                    snapshot: &snapshot,
                    target_cfg: &target_cfg,
                    build_context: Phase1BuildContext::default(),
                },
                &packages,
                &symbols,
                &paths
            ),
            Err(PackageScopesError::PackageMismatch)
        ));
    }
}
