//! Narrow, compositional checks for flat primitive-local function bodies.

use super::literal::{
    PrimitiveLiteralResult, check_primitive_literal, is_integer_primitive,
    supports_primitive_literal,
};
use super::results::{
    PartialTypeckResults, PartialTypeckResultsBuildError, PartialTypeckResultsBuilder,
};
use crate::ty::TyInterner;
use sai_hir::body::Body;
use sai_hir::expressions::{
    Arm, BinOp, Block, Expr, ExprKind, FmtPiece, Label, LoopSource, MatchSource, Stmt, StmtKind,
    UnOp,
};
use sai_hir::literals::Lit;
use sai_hir::patterns::{BindingMode, Pat, PatKind, PatRangeEnd};
use sai_hir::types::{LangItem, PathRoot, Ty};
use sai_hir::{BindingId, HirId, OwnerId, Safety, Symbol};
use sai_intern::Interner;
use sai_resolve::prelude::PrimTy;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// Facts resolved by the owner-aware driver before body checking.
///
/// The maps are intentionally small and snapshot-independent. The driver
/// inserts only direct built-in primitive type paths, eligible immutable
/// parameter types, and local path resolutions from the current owner analysis.
pub struct PrimitiveBodyInput<'a, 'hir> {
    pub body: &'a Body<'hir>,
    /// `Some` checks the tail against the primitive return type. `None`
    /// means the body checks against `()` — a value tail discards its
    /// result (spec 6.11.1/6.25.2), so it is synthesized without an
    /// expectation and any type is accepted.
    pub return_type: Option<PrimTy>,
    pub initial_bindings: &'a HashMap<BindingId, PrimTy>,
    /// Tuple/array-typed parameter bindings admitted by the owner-aware
    /// driver — the shapes intern into the composite arena at body-check
    /// start, so `t.0` projects through the usual composite machinery.
    pub composite_initial_bindings: Option<&'a HashMap<BindingId, CompositeBindingShape>>,
    /// Composite tuple/array return type admitted by the owner-aware
    /// driver — the shape interns into the composite arena at body-check
    /// start, so a composite literal tail checks against it elementwise.
    pub composite_return_shape: Option<&'a CompositeBindingShape>,
    /// Composite type annotations on `let` statements, keyed by the
    /// annotation type node — `let t: (I32, I64) = ..` checks the
    /// initializer against the shape and binds the local to it.
    pub composite_annotations: Option<&'a HashMap<HirId, CompositeBindingShape>>,
    /// Nominal record-typed parameter bindings admitted by the
    /// owner-aware driver — slice one seeds them opaque: the value
    /// cannot be constructed or projected yet, so every use gates.
    pub nominal_initial_bindings: Option<&'a HashMap<BindingId, sai_hir::DefId>>,
    /// Record-typed `let` annotations (`let n: N = ..`) admitted by the
    /// owner-aware driver, keyed by the annotation type node — the
    /// initializer checks against the record type and the binding is
    /// nominal.
    pub nominal_annotations: Option<&'a HashMap<HirId, sai_hir::DefId>>,
    /// Unannotated `if`/`match` initializers whose branches all yield
    /// one record type, inferred driver-side from constructor,
    /// projection, and call-output scan products. The initializer
    /// checks branch-wise against the inferred type exactly like an
    /// annotated `let` does.
    pub nominal_inferred_inits: Option<&'a HashMap<HirId, sai_hir::DefId>>,
    /// Nominal record return type admitted by the owner-aware driver —
    /// slice one accepts only pass-through tails: a path whose binding
    /// is the same record type. Other tail shapes gate.
    pub nominal_return_def: Option<sai_hir::DefId>,
    /// Nominal types with `PartialEq` evidence — the driver admits a
    /// nominal type into this set only after validating a
    /// `@derive(PartialEq)` spelling on its declaration, so kernel-side
    /// equality stays evidence-complete: scan paths that never verified
    /// a derivation leave the type out and the comparison keeps gating.
    pub partial_eq_nominals: Option<&'a HashSet<sai_hir::DefId>>,
    /// The synthesized `sai:core` `Option` enum's nominal identity —
    /// builtin methods like the integer `checked_*` family yield
    /// `Option<Self>`, which primitive outputs cannot represent.
    pub core_option_def: Option<sai_hir::DefId>,
    /// The body-wide unique instantiation of `Option`'s parameter when
    /// it is exactly one primitive leaf: `Some(Some(p))`. `Some(None)`
    /// means the instantiation exists but is not a primitive leaf;
    /// `None` means no `Option` instantiation was seeded in the body.
    /// A `checked_*` receiver consistent with the leaf sounds; any
    /// mismatch gates — instantiation-level diagnostics are a later
    /// slice.
    pub core_option_primitive_leaf: Option<Option<PrimTy>>,
    /// Record construction call sites admitted by the owner-aware
    /// driver, keyed by the call expression — slice one covers records
    /// whose fields are all primitive. Structural errors (duplicate,
    /// unknown, missing, or unnamed fields) are diagnosed driver-side;
    /// the kernel checks the initializer of every named known field.
    pub record_constructor_sites: Option<&'a HashMap<HirId, RecordConstructorSite>>,
    /// `Str`-typed parameter bindings admitted by the owner-aware driver —
    /// `Str` is not a `PrimTy`, so these bind `LocalType::Str`.
    pub str_bindings: Option<&'a HashSet<BindingId>>,
    /// Local annotation nodes (`let s: Str = ..`) whose type spells `Str`.
    /// The driver resolves them textually the way `primitive_types` maps
    /// primitive annotation nodes.
    pub str_annotations: Option<&'a HashSet<HirId>>,
    pub primitive_types: &'a HashMap<HirId, PrimTy>,
    /// Direct `self.field` projection types resolved by the owner-aware
    /// driver. Other field expressions remain outside this body slice.
    pub self_field_projections: Option<&'a HashMap<HirId, PrimTy>>,
    /// Unit enum variant constructions (`Color.Red`): the field
    /// expression's hir id keys the enum's nominal identity.
    pub enum_unit_variant_sites: Option<&'a HashMap<HirId, sai_hir::DefId>>,
    pub enum_tuple_variant_sites:
        Option<&'a HashMap<HirId, (sai_hir::DefId, Vec<ConstructorFieldType>)>>,
    pub enum_record_variant_sites:
        Option<&'a HashMap<HirId, (sai_hir::DefId, Vec<(sai_hir::Symbol, ConstructorFieldType)>)>>,
    pub enum_pattern_sites: Option<&'a HashMap<HirId, EnumPatternSite>>,
    pub enum_variant_counts: Option<&'a HashMap<sai_hir::DefId, usize>>,
    pub nominal_field_projections: Option<&'a HashMap<HirId, sai_hir::DefId>>,
    pub array_field_projections: Option<&'a HashMap<HirId, (ConstructorFieldType, usize)>>,
    /// Tuple-typed record-field projections keyed by the field
    /// expression — `r.pair` interns its element leaves into the
    /// composite arena exactly like an array-typed field projection
    /// does, so `.0` indexes through the usual tuple machinery.
    pub tuple_field_projections: Option<&'a HashMap<HirId, Vec<ConstructorFieldType>>>,
    pub array_filled_sites: Option<&'a HashMap<HirId, (ConstructorFieldType, usize)>>,
    /// Direct `self.field` projections whose names were diagnosed as
    /// unknown by the owner-aware driver. These act as error types so later
    /// local uses do not produce cascading primitive-type errors.
    pub unknown_self_fields: Option<&'a HashSet<HirId>>,
    /// Direct `self.field` projections of `Str` family (`type` decl field
    /// typed `Str` — outside `PrimTy`). A `let` binding initialized from
    /// one becomes a `Str` local.
    pub str_self_field_projections: Option<&'a HashMap<HirId, &'static str>>,
    /// Path and module-member expressions the owner-aware driver resolved
    /// to a `const` item (`LIMIT`, `helper2.LIMIT`): the const's declared
    /// type stands in for the value position. `Str` is not a `PrimTy`,
    /// so the map carries its own kind.
    pub const_path_types: Option<&'a HashMap<HirId, ConstPathType>>,
    pub local_paths: &'a HashMap<HirId, BindingId>,
    /// Direct, supported function signatures resolved for call expressions
    /// in this owner's simple block.
    pub call_signatures: Option<&'a HashMap<HirId, PrimitiveCallSignature>>,
    /// `var` parameter bindings admitted by the owner-aware driver — the
    /// assignable parameters (§7.2.4).
    pub mutable_params: Option<&'a HashSet<BindingId>>,
    pub symbols: &'a Interner,
    pub pointer_width: u8,
}

/// A composite parameter or binding shape projected by the owner-aware
/// driver for tuple and array type positions. Primitive and `Str` leaves
/// keep the direct scalar fragment; composites recurse.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CompositeBindingShape {
    Primitive(PrimTy),
    Str,
    Nominal(sai_hir::DefId),
    Tuple(Vec<CompositeBindingShape>),
    Array {
        elem: Box<CompositeBindingShape>,
        len: usize,
    },
}

fn intern_composite_shape(
    shape: &CompositeBindingShape,
    arena: &mut Vec<CompositeType>,
) -> LocalType {
    match shape {
        CompositeBindingShape::Primitive(primitive) => LocalType::Concrete(*primitive),
        CompositeBindingShape::Str => LocalType::Str,
        CompositeBindingShape::Nominal(def) => LocalType::Nominal(*def),
        CompositeBindingShape::Tuple(elements) => {
            let elements = elements
                .iter()
                .map(|element| intern_composite_shape(element, arena))
                .collect();
            arena.push(CompositeType::Tuple(elements));
            LocalType::Composite(arena.len() - 1)
        }
        CompositeBindingShape::Array { elem, len } => {
            let elem = intern_composite_shape(elem, arena);
            arena.push(CompositeType::Array { elem, len: *len });
            LocalType::Composite(arena.len() - 1)
        }
    }
}

/// A direct function signature projected by the owner-aware driver for one
/// call site. The call site and callee identities are both checked before use.
/// A record construction site's shape: the constructed record's
/// identity and its primitive field types keyed by field name. The
/// driver keys sites by the call expression's `HirId`.
/// A resolved enum variant pattern in a `match` arm: `Color.Red` or
/// `Shape.Circle(r)`. `variant` is the declaration-order index used for
/// exhaustiveness coverage; `payload` is empty for unit variants.
#[derive(Clone, Debug)]
pub struct EnumPatternSite {
    pub def: sai_hir::DefId,
    pub variant: usize,
    pub payload: Vec<ConstructorFieldType>,
    /// Record-shaped variant fields keyed by the pattern argument's own
    /// symbol — the same trick construction sites use, since interning
    /// is global. `None` for unit and tuple variants.
    pub record: Option<Vec<(sai_hir::Symbol, ConstructorFieldType)>>,
}

/// Body-checking mode for enum match arms: primitive-return tails check
/// against the expected type, unit positions check statement-shaped
/// bodies, and inferred initializers join arm bodies literal-wise.
#[derive(Clone, Copy)]
enum EnumMatchMode {
    Expected(LocalType),
    Unit,
    LiteralJoin,
}

#[derive(Clone, Debug)]
pub struct RecordConstructorSite {
    pub def: sai_hir::DefId,
    pub fields: Vec<(sai_hir::Symbol, ConstructorFieldType)>,
}

/// A record constructor field's type: primitive fields check against
/// their coercion type, `Str` fields against the string initializer
/// rules. Tuple fields carry their element leaves recursively — the
/// scan restricts admission to flat scalar elements, so the recursion
/// only nests where later slices deliberately admit it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConstructorFieldType {
    Primitive(PrimTy),
    Str,
    Record(sai_hir::DefId),
    Unit,
    Array {
        elem: Box<ConstructorFieldType>,
        len: usize,
    },
    Tuple(Vec<ConstructorFieldType>),
}

/// The `LocalType` a constructor leaf type installs for a binding:
/// primitives are concrete literal families, `Str` and nominal leaves
/// carry their identities.
fn local_type_of_leaf(leaf: &ConstructorFieldType) -> LocalType {
    match leaf {
        ConstructorFieldType::Primitive(primitive) => LocalType::Concrete(*primitive),
        ConstructorFieldType::Str => LocalType::Str,
        ConstructorFieldType::Record(def) => LocalType::Nominal(*def),
        ConstructorFieldType::Array { .. }
        | ConstructorFieldType::Tuple(_)
        | ConstructorFieldType::Unit => LocalType::Error(None),
    }
}

/// The primitive family of a leaf, when it is one — literal payload
/// patterns only check against primitive positions; other leaves gate.
fn primitive_of_leaf(leaf: &ConstructorFieldType) -> Option<PrimTy> {
    match leaf {
        ConstructorFieldType::Primitive(primitive) => Some(*primitive),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrimitiveCallSignature {
    pub callee: HirId,
    pub parameters: Vec<PrimitiveCallParameter>,
    pub output: PrimitiveCallOutput,
}

/// What a direct call yields: a primitive literal family, `Str`, a
/// record, a composite, or unit. `Str` is not a `PrimTy`, so `-> Str`
/// callees need their own output kind; composite outputs carry the
/// driver-projected shape like composite parameters do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrimitiveCallOutput {
    Primitive(PrimTy),
    Str,
    Record(sai_hir::DefId),
    Composite(CompositeBindingShape),
    Unit,
}

/// What a direct call's explicit parameter accepts: a primitive literal
/// family or `Str`. A `Str` parameter takes `Str` arguments —
/// `take_str(s)` / `take_str("a")` — and rejects primitives the same
/// way a `Str` annotation does.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrimitiveCallParameter {
    Primitive(PrimTy),
    Str,
    Record(sai_hir::DefId),
    /// A tuple or array parameter — arguments check leaf-wise against
    /// the interned shape exactly like composite annotated
    /// initializers do (spec 6.5.1).
    Composite(CompositeBindingShape),
}

/// The declared type of a const reference the driver resolved: a
/// primitive literal family or `Str`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConstPathType {
    Primitive(PrimTy),
    Str,
}

/// Result of checking a function body in the annotated-local slice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrimitiveBodyCheck {
    /// The owner or expression shape is outside this slice.
    Unsupported,
    /// The shape is supported; errors, if any, are anchored by HIR node IDs.
    /// Trustworthy type results are an owner-scoped partial projection and may
    /// be present alongside diagnostics for other expressions.
    Supported {
        errors: Vec<PrimitiveBodyError>,
        type_results: PrimitiveBodyTypeResults,
    },
}

/// Trustworthy primitive facts produced by the bounded primitive-local body
/// checker.
///
/// This is deliberately not a complete type-checking result: unsupported,
/// unresolved, and error-tainted expressions or bindings are omitted. The
/// owner is explicit because `BindingId` is only meaningful within one HIR
/// owner; each `HirId` is also checked against this owner before insertion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrimitiveBodyTypeResults {
    partial_results: PartialTypeckResults,
}

impl PrimitiveBodyTypeResults {
    fn from_partial_results(partial_results: PartialTypeckResults) -> Self {
        Self { partial_results }
    }

    /// Add sparse canonical primitive type facts using the session's shared
    /// semantic interner.
    ///
    /// The underlying primitive facts are already taint-filtered. This only
    /// derives canonical types for those exact facts and cannot restore an
    /// omitted expression or binding.
    pub fn with_canonical_primitive_types(mut self, interner: &TyInterner) -> Self {
        self.partial_results = self
            .partial_results
            .with_canonical_primitive_types(interner);
        self
    }

    pub const fn owner(&self) -> OwnerId {
        self.partial_results.owner()
    }

    pub fn expression_type(&self, expression: HirId) -> Option<PrimTy> {
        self.partial_results.expression_type(expression)
    }

    pub fn binding_type(&self, binding: BindingId) -> Option<PrimTy> {
        self.partial_results.binding_type(binding)
    }

    pub fn expression_types(&self) -> &HashMap<HirId, PrimTy> {
        self.partial_results.expression_types()
    }

    pub fn binding_types(&self) -> &HashMap<BindingId, PrimTy> {
        self.partial_results.binding_types()
    }

    /// The sparse owner-scoped facts underlying this compatibility view.
    ///
    /// The returned value remains primitive-only and does not satisfy the
    /// complete `TypeckResults` contract.
    pub fn partial_results(&self) -> &PartialTypeckResults {
        &self.partial_results
    }
}

/// One semantic error found in a supported body shape.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrimitiveBodyError {
    pub node: HirId,
    pub kind: PrimitiveBodyErrorKind,
}

/// What a nominal expectation was met by: a literal (never nominal),
/// a scalar type, or a different nominal type — all certain mismatches.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NominalMismatchOperand {
    Literal(PrimitiveLiteralKind),
    Scalar(ScalarType),
    Nominal(sai_hir::DefId),
}

/// The non-composite side of a composite/scalar mismatch: a literal
/// names its literal kind (never a type), and an exactly typed scalar
/// names its type. Composite and nominal operands stay outside this
/// slice — composites unify leaf-wise and nominals need their own
/// declared-name display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CompositeMismatchOperand {
    Literal(ScalarLiteralKind),
    Scalar(ScalarType),
    /// A record or enum value: nothing nominal ever coerces to a
    /// tuple or array shape. The driver renders the def's declared
    /// name like the other nominal-display diagnostics.
    Nominal(sai_hir::DefId),
    /// A composite value of the opposite kind — tuple patterns only
    /// destructure tuples and slice patterns only destructure arrays,
    /// so the wrong composite kind is a certain mismatch carrying its
    /// reconstructed display tree.
    Composite(CompositeBindingShape),
}

/// The semantic error kind, without snapshot-bound diagnostics or source spans.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrimitiveBodyErrorKind {
    LiteralTypeMismatch {
        expected: PrimTy,
        found: PrimitiveLiteralKind,
    },
    LiteralOutOfRange {
        expected: PrimTy,
        found: PrimitiveLiteralKind,
    },
    TypeMismatch {
        expected: PrimTy,
        found: PrimTy,
    },
    /// A statement-only block evaluates to `()`, which never coerces to
    /// the primitive expectation — the body is missing its value tail.
    MissingBlockTail {
        expected: PrimTy,
    },
    /// `t.N` with `N` not less than the tuple's arity (spec 6.6.2).
    TupleIndexOutOfRange,
    /// A tuple pattern whose element count differs from the tuple type's
    /// arity (spec 6.21.2): `expected` is the type's arity.
    PatternArityMismatch {
        expected: usize,
        found: usize,
    },
    /// A destructuring pattern whose initializer never yields the
    /// composite kind the pattern destructures — a tuple pattern
    /// against a non-tuple or a slice pattern against a non-array is a
    /// `TYPE_MISMATCH` (spec: slice patterns mismatch even `Vec<U>`,
    /// N-C-36). `pattern_tuple` selects the pattern side's article.
    PatternTypeMismatch {
        pattern_tuple: bool,
        found: CompositeMismatchOperand,
    },
    /// A nested slice pattern whose element is not an array —
    /// mirroring `TuplePatternOnNonTuple` for nested tuples.
    SlicePatternOnNonArray,
    /// Or-pattern alternatives bind the same name at different payload
    /// types — `OR_PATTERN_BINDING_MISMATCH` (spec 3.14).
    OrPatternBindingTypeMismatch,
    /// A `let`-`else` whose pattern cannot fail to match — the `else`
    /// clause is dead (spec 6.12.2).
    LetElseIrrefutable,
    /// A refutable constructor pattern in plain `let` — spec 6.12.1
    /// requires irrefutable patterns there.
    RefutablePatternInLet,
    /// A method name missing on a receiver whose type the kernel
    /// resolves fully — `x.frobnicate()` at an integer receiver.
    MethodNotFound,
    /// A `let`-`else` whose else block does not diverge — its type is
    /// not `Never` (spec 6.12.2).
    LetElseNotDiverging,
    /// A tuple pattern against a non-tuple element type (spec 6.21.2
    /// TYPE_MISMATCH): the pattern requires a tuple but the value is a
    /// scalar or inference variable.
    TuplePatternOnNonTuple,
    /// A tuple or array literal checked against a primitive expectation —
    /// composite literals never coerce to primitive types (spec 6.3.1),
    /// so this is always a mismatch regardless of inference.
    CompositeLiteralAgainstPrimitive {
        expected: PrimTy,
        tuple: bool,
    },
    CompositeArityMismatch {
        tuple: bool,
        expected: usize,
        found: usize,
    },
    /// A tuple literal checked against an array shape or an array
    /// literal checked against a tuple shape — composite literals never
    /// coerce across the tuple/array boundary, so this is always a
    /// mismatch regardless of inference.
    CompositeShapeMismatch {
        expected_tuple: bool,
    },
    ConstPatternType {
        found: ScalarType,
    },
    RangePatternType {
        found: PrimTy,
    },
    /// `expected <type>, found <type>` where either side may be `Str` —
    /// `Str` is not a `PrimTy`, so `TypeMismatch` cannot name it.
    ScalarTypeMismatch {
        expected: ScalarType,
        found: ScalarType,
    },
    /// `expected <type>, found <literal>` where the expected side may be
    /// `Str`.
    ScalarLiteralTypeMismatch {
        expected: ScalarType,
        found: ScalarLiteralKind,
    },
    /// `expected <literal>, found <type>` — the mirror of
    /// `ScalarLiteralTypeMismatch` for positions where the literal
    /// variable is the established type and the concrete scalar is the
    /// newcomer (`[1, true]` blames `true`).
    LiteralScalarTypeMismatch {
        expected: ScalarLiteralKind,
        found: ScalarType,
    },
    /// `expected <nominal type>, found <type-or-literal>` — a nominal
    /// expectation met by something the kernel types exactly: nothing
    /// nominal is a literal, and a concrete scalar, `Str` or a
    /// different nominal type never coerces to the expectation. The
    /// driver renders the def's declared name.
    NominalTypeMismatch {
        expected: sai_hir::DefId,
        found: NominalMismatchOperand,
    },
    /// `expected <composite type>, found <type-or-literal>` — a
    /// composite expectation met by something the kernel types exactly
    /// that is not a composite: a literal, a concrete scalar, or `Str`
    /// never coerces to a tuple or array shape. The expected tree
    /// carries primitive leaves only, mirroring the driver-projected
    /// shapes, and renders like the source spelling (`(I32, Bool)`,
    /// `Array<I32, 3>`).
    CompositeTypeMismatch {
        expected: CompositeBindingShape,
        found: CompositeMismatchOperand,
    },
    /// `expected <scalar>, found <composite type>` — a primitive or
    /// `Str` expectation met by a composite value: a tuple or array
    /// never coerces to a scalar. The converse of
    /// `CompositeTypeMismatch`, carrying the found composite as a
    /// reconstructed display tree with primitive leaves.
    CompositeValueTypeMismatch {
        expected: ScalarType,
        found: CompositeBindingShape,
    },
    /// `expected <scalar>, found <nominal type>` — a primitive or
    /// `Str` expectation met by a record or enum value: nothing
    /// nominal ever coerces to a scalar. The driver renders the
    /// def's declared name, mirroring `CompositeValueTypeMismatch`.
    NominalValueTypeMismatch {
        expected: ScalarType,
        found: sai_hir::DefId,
    },
    /// `expected <composite type>, found `()`` — a statement-only
    /// block where a composite value is expected: the missing tail is
    /// a certain mismatch once divergence analysis rules out `Never`.
    MissingCompositeBlockTail {
        expected: CompositeBindingShape,
    },
    /// `expected <composite type>, found `()`` — a bare `return` in a
    /// body signing a composite return: the unit value never coerces
    /// to the tuple or array shape.
    MissingCompositeReturnValue {
        expected: CompositeBindingShape,
    },
    OperatorNotSupported {
        operator: BinOp,
        operand: PrimitiveOperatorOperand,
    },
    OperatorTraitNotSupported {
        operator: BinOp,
        left: PrimTy,
        right: PrimTy,
    },
    DeferredOperatorTraitNotSupported {
        operator: BinOp,
        left: PrimTy,
        right: PrimTy,
    },
    UnaryOperatorNotSupported {
        operator: UnOp,
        operand: PrimTy,
    },
    WrongArgumentCount {
        expected: usize,
        found: usize,
    },
    NamedArgumentOnFunction {
        name_span: sai_hir::Span,
    },
    AssignToImmutable,
    InvalidAssignTarget,
    BreakOutsideLoop,
    ContinueOutsideLoop,
    InvalidBreakValue,
    UndeclaredLabel,
    LabelShadowed,
    MissingReturnValue {
        expected: PrimTy,
    },
    EmptyRangePattern,
    NonExhaustiveMatch,
    UnreachablePattern,
}

/// An operand description for an unsupported primitive operator diagnostic.
/// Float literals can still be unresolved when checked, so they must not be
/// reported as a concrete `F64` prematurely.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrimitiveOperatorOperand {
    Concrete(PrimTy),
    FloatingPointLiteral,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrimitiveComparisonResult {
    Bool,
    TypeMismatch { expected: PrimTy, found: PrimTy },
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrimitiveArithmeticResult {
    Type(PrimTy),
    TypeMismatch { expected: PrimTy, found: PrimTy },
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrimitiveBoolOperandResult {
    Bool,
    TypeMismatch { found: PrimTy },
    Unsupported,
}

/// A scalar type the bounded checker can name: a primitive or `Str`
/// (`Str` is `Adt(str)` — a nominal type outside `PrimTy`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarType {
    Primitive(PrimTy),
    Str,
}

/// The literal family a `Str`-position mismatch names: the primitive
/// literal kinds plus the `Str` (`"a"`) and `Slice<Byte>` (`b"a"`)
/// literals `primitive_literal_kind` excludes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarLiteralKind {
    Primitive(PrimitiveLiteralKind),
    Str,
    ByteStr,
}

/// Scalar literal classes supported by the primitive literal kernel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrimitiveLiteralKind {
    Integer,
    FloatingPoint,
    Bool,
    Byte,
    Character,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalType {
    Concrete(PrimTy),
    /// `Str` — a nominal type outside `PrimTy` (spec 6.8.7 admits it as a
    /// comparison operand; every other operator position stays gated).
    Str,
    LiteralVariable(usize),
    ErrorLiteralVariable(usize),
    Error(Option<PrimTy>),
    /// A tuple or array type — the index keys the `composite_types` arena
    /// on the context, keeping `LocalType` itself `Copy`.
    Composite(usize),
    /// A nominal record type — the `DefId` of the type declaration is the
    /// type identity. Slice one seeds the binding as opaque: the value
    /// cannot be constructed, projected, or compared yet, so every use
    /// beyond binding and passing gates.
    Nominal(sai_hir::DefId),
}

/// Composite type storage for tuple and array literals in `let`
/// initializers. Element types keep the kernel's inference representation,
/// so `[1, x]` at a later `U8` constraint still range-checks the literal
/// element.
#[derive(Clone, Debug)]
enum CompositeType {
    Tuple(Vec<LocalType>),
    Array { elem: LocalType, len: usize },
}

#[derive(Clone, Copy, Debug)]
struct LiteralSite<'hir> {
    literal: Lit<'hir>,
    origin: HirId,
}

#[derive(Clone, Copy, Debug)]
struct PendingOperatorTraitSite {
    operator: BinOp,
    expression: HirId,
    diagnostic_index: usize,
}

#[derive(Clone, Copy, Debug)]
struct PendingNegTraitSite {
    expression: HirId,
    diagnostic_index: usize,
}

#[derive(Clone, Debug)]
struct LiteralVariable<'hir> {
    literal: Lit<'hir>,
    kind: PrimitiveLiteralKind,
    origin: HirId,
    additional_site: Option<LiteralSite<'hir>>,
    /// `x + y`-style operands merge two variables: a child resolves to
    /// whatever type its parent resolves to.
    merged_with: Option<usize>,
    resolved: Option<PrimTy>,
    pending_operator_traits: Vec<PendingOperatorTraitSite>,
    pending_neg_traits: Vec<PendingNegTraitSite>,
}

/// Check a flat sequence of immutable primitive locals and a local-path tail.
///
/// Direct scalar literals, plain paths to earlier bindings, comparisons
/// between concrete primitive paths or one path and one scalar literal, one
/// top-level logical operation between Bool paths, and direct arithmetic
/// between matching concrete numeric paths are accepted as initializers. A
/// Direct numeric literals are accepted on either side of `+`, `-`, `*`, and
/// `/` when paired with an eligible concrete numeric path. `%` accepts integer
/// paths and direct integer literals; float `%` returns an operator diagnostic.
/// Char-left bitwise diagnostics accept resolved numeric literal computations
/// through unannotated plain-path copies when no additional literal site exists.
/// They also defer through unannotated copies of direct integer-literal
/// addition, subtraction, multiplication, division, remainder, bitwise, and
/// wrapping-arithmetic pairs, preserving both literal sites on the shared
/// inference variable.
/// Unary `~` accepts direct integer/Byte literals, concrete integer/Byte
/// paths, and unresolved direct integer-literal paths with simple aliases.
/// Unary `-` in a direct-call argument also defers through an unresolved
/// direct integer- or float-literal local or its simple unannotated
/// plain-path alias so the parameter expectation resolves the shared
/// literal variable before the `Neg` trait check runs.
/// Unannotated numeric literals retain one inference variable across copies
/// until a coercion site or the tail constrains it. Other body forms remain
/// unsupported until their own type-checking slices are implemented.
pub fn check_primitive_local_block_body(input: PrimitiveBodyInput<'_, '_>) -> PrimitiveBodyCheck {
    if let Some(return_type) = input.return_type
        && !supports_primitive_literal(return_type)
    {
        return PrimitiveBodyCheck::Unsupported;
    }
    let binding_nodes = input
        .body
        .params
        .iter()
        .map(|parameter| (parameter.binding, parameter.hir_id))
        .collect();
    let mut seeded_composite_types = Vec::new();
    let mut composite_seed_bindings: HashMap<BindingId, LocalType> = HashMap::new();
    if let Some(composites) = input.composite_initial_bindings {
        for (binding, shape) in composites {
            let local_type = intern_composite_shape(shape, &mut seeded_composite_types);
            composite_seed_bindings.insert(*binding, local_type);
        }
    }
    let composite_return_type = input
        .composite_return_shape
        .map(|shape| intern_composite_shape(shape, &mut seeded_composite_types));
    let mut known_bindings: HashMap<BindingId, LocalType> = input
        .initial_bindings
        .iter()
        .map(|(binding, ty)| (*binding, LocalType::Concrete(*ty)))
        .collect();
    for (binding, local_type) in &composite_seed_bindings {
        known_bindings.insert(*binding, *local_type);
    }
    if let Some(str_bindings) = input.str_bindings {
        for binding in str_bindings {
            known_bindings.insert(*binding, LocalType::Str);
        }
    }
    if let Some(nominals) = input.nominal_initial_bindings {
        for (binding, def) in nominals {
            known_bindings.insert(*binding, LocalType::Nominal(*def));
        }
    }
    let binding_type_candidates = known_bindings.clone();
    let trusted_bindings = input
        .initial_bindings
        .keys()
        .copied()
        .chain(input.str_bindings.into_iter().flatten().copied())
        .chain(
            input
                .composite_initial_bindings
                .into_iter()
                .flatten()
                .map(|(binding, _)| *binding),
        )
        .chain(
            input
                .nominal_initial_bindings
                .into_iter()
                .flatten()
                .map(|(binding, _)| *binding),
        )
        .collect();
    let mut expression_nodes = HashMap::new();
    if matches!(input.body.value.kind, ExprKind::Block(_)) {
        collect_primitive_expression_nodes(&input.body.value, &mut expression_nodes);
    }
    let mutable_bindings: HashSet<BindingId> = input
        .mutable_params
        .map(|params| params.iter().copied().collect())
        .unwrap_or_default();
    let mut context = FnCtxt {
        input,
        known_bindings,
        mutable_bindings,
        binding_type_candidates,
        binding_candidate_order: Vec::new(),
        binding_initializer_roots: HashMap::new(),
        binding_nodes,
        annotated_bindings: HashSet::new(),
        binding_annotation_types: HashMap::new(),
        trusted_bindings,
        expression_type_candidates: RefCell::new(HashMap::new()),
        expression_nodes,
        direct_unannotated_integer_literals: HashSet::new(),
        unannotated_integer_literal_aliases: HashSet::new(),
        resolved_computed_literal_paths: HashSet::new(),
        unannotated_integer_addition_pair_paths: HashSet::new(),
        unannotated_integer_subtraction_pair_paths: HashSet::new(),
        unannotated_integer_multiplication_pair_paths: HashSet::new(),
        unannotated_integer_division_pair_paths: HashSet::new(),
        unannotated_integer_remainder_pair_paths: HashSet::new(),
        unannotated_integer_wrapping_pair_paths: HashSet::new(),
        unannotated_integer_bitwise_pair_paths: HashSet::new(),
        direct_unannotated_float_literals: HashSet::new(),
        unannotated_float_literal_aliases: HashSet::new(),
        deferred_neg_result_bindings: HashSet::new(),
        deferred_bitnot_result_bindings: HashSet::new(),
        pending_operator_trait_count: 0,
        literal_variables: Vec::new(),
        composite_types: seeded_composite_types,
        composite_return_type,
        loop_stack: Vec::new(),
        errors: Vec::new(),
        validated_projection_bases: HashSet::new(),
    };
    let ExprKind::Block(block) = context.input.body.value.kind else {
        return PrimitiveBodyCheck::Unsupported;
    };
    if context.check_block(block).is_err() {
        return PrimitiveBodyCheck::Unsupported;
    }
    // Backstop: projections in branch tails and other positions the
    // statement/tail hooks do not reach validate here — their integer
    // literals may already be locked, so a late validation errs on the
    // conservative side rather than skipping the base check entirely.
    if context
        .validate_projection_bases_in_mode(&context.input.body.value.clone(), true)
        .is_err()
    {
        return PrimitiveBodyCheck::Unsupported;
    }
    let type_results = context.primitive_body_type_results();
    PrimitiveBodyCheck::Supported {
        errors: context.errors,
        type_results,
    }
}

/// The checked result of an admissible value expression, with the
/// deferred-operator flags the `let` path uses for provenance tracking.
struct InitializerCheck {
    local_type: LocalType,
    deferred_neg_result: bool,
    deferred_bitnot_result: bool,
}

struct FnCtxt<'a, 'hir> {
    input: PrimitiveBodyInput<'a, 'hir>,
    known_bindings: HashMap<BindingId, LocalType>,
    mutable_bindings: HashSet<BindingId>,
    binding_type_candidates: HashMap<BindingId, LocalType>,
    binding_candidate_order: Vec<BindingId>,
    binding_initializer_roots: HashMap<BindingId, HirId>,
    binding_nodes: HashMap<BindingId, HirId>,
    annotated_bindings: HashSet<BindingId>,
    /// Primitive annotation types per binding — an error-typed annotated
    /// binding still assigns at its annotation, not the literal default.
    binding_annotation_types: HashMap<BindingId, PrimTy>,
    trusted_bindings: HashSet<BindingId>,
    expression_type_candidates: RefCell<HashMap<HirId, LocalType>>,
    expression_nodes: HashMap<HirId, Expr<'hir>>,
    direct_unannotated_integer_literals: HashSet<BindingId>,
    unannotated_integer_literal_aliases: HashSet<BindingId>,
    resolved_computed_literal_paths: HashSet<BindingId>,
    unannotated_integer_addition_pair_paths: HashSet<BindingId>,
    unannotated_integer_subtraction_pair_paths: HashSet<BindingId>,
    unannotated_integer_multiplication_pair_paths: HashSet<BindingId>,
    unannotated_integer_division_pair_paths: HashSet<BindingId>,
    unannotated_integer_remainder_pair_paths: HashSet<BindingId>,
    unannotated_integer_wrapping_pair_paths: HashSet<BindingId>,
    unannotated_integer_bitwise_pair_paths: HashSet<BindingId>,
    direct_unannotated_float_literals: HashSet<BindingId>,
    unannotated_float_literal_aliases: HashSet<BindingId>,
    deferred_neg_result_bindings: HashSet<BindingId>,
    deferred_bitnot_result_bindings: HashSet<BindingId>,
    pending_operator_trait_count: usize,
    literal_variables: Vec<LiteralVariable<'hir>>,
    composite_types: Vec<CompositeType>,
    composite_return_type: Option<LocalType>,
    loop_stack: Vec<LoopFrame>,
    errors: Vec<PrimitiveBodyError>,
    validated_projection_bases: HashSet<HirId>,
}

/// One entry of the `Γ.loops` stack (§6.15): the enclosing loop's label and
/// whether it came from `loop` or a `while`/`for` desugaring.
struct LoopFrame {
    label: Option<Symbol>,
    source: LoopSource,
    break_state: LoopBreakState,
}

/// The loop's `β` (§6.16.1): each `break v` coerces `v ⇐ β`, and a bare
/// `break` unifies `β` with `()`. The primitive kernel has no `()` type, so
/// mixing bare and valued breaks reports `INVALID_BREAK_VALUE` instead of a
/// type mismatch. A literal `break` value keeps `β` as a literal variable
/// until a concrete break value resolves it or the loop ends and it
/// defaults like any other unresolved literal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoopBreakState {
    Unfixed,
    Bare,
    Concrete(PrimTy),
    /// `β` is a composite shape — interned in the composite arena like
    /// parameter and output shapes. Break values check leaf-wise
    /// against it exactly like composite return tails do.
    Composite(usize),
    LiteralVariable(usize),
    /// `β` joined `Str` — only `Str` break values fit; a concrete or
    /// literal value reports the `Str` mismatch.
    Str,
}

/// Bound on nested `loop`-body scans inside a single `Str`-shape
/// probe: keeps `let a = loop { .. }` chains linear in the admitted
/// slice instead of multiplying block scans.
const STR_LOOP_SCAN_FUEL: usize = 64;

impl<'a, 'hir> FnCtxt<'a, 'hir> {
    fn primitive_body_type_results(&self) -> PrimitiveBodyTypeResults {
        let owner = self.input.body.owner;
        // Warning-class diagnostics (`UNREACHABLE_PATTERN` is a warning per
        // spec) do not taint: the match still type-checks, so its result
        // type must flow downstream.
        let error_nodes = self
            .errors
            .iter()
            .filter(|error| error.kind != PrimitiveBodyErrorKind::UnreachablePattern)
            .map(|error| error.node)
            .collect::<HashSet<_>>();
        let unknown_self_fields = self.input.unknown_self_fields;
        let mut tainted_bindings = self
            .known_bindings
            .keys()
            .filter(|binding| {
                !self.trusted_bindings.contains(binding)
                    && !self.annotated_bindings.contains(binding)
            })
            .copied()
            .collect::<HashSet<_>>();
        // The supported checker visits one flat block in source order, and a
        // local path can resolve only to a parameter or an earlier binding.
        // A single pass therefore propagates taint transitively without
        // rescanning every candidate after each newly-tainted declaration.
        for binding in &self.binding_candidate_order {
            if self.annotated_bindings.contains(binding) || tainted_bindings.contains(binding) {
                continue;
            }
            let initializer = self
                .binding_initializer_roots
                .get(binding)
                .and_then(|initializer| self.expression_nodes.get(initializer));
            let initializer_is_tainted = initializer.map_or(true, |initializer| {
                expression_has_primitive_result_taint(
                    initializer,
                    &error_nodes,
                    unknown_self_fields,
                    self.input.local_paths,
                    &tainted_bindings,
                )
            });
            if initializer_is_tainted {
                tainted_bindings.insert(*binding);
            }
        }
        let expression_types: HashMap<HirId, PrimTy> = self
            .expression_type_candidates
            .borrow()
            .iter()
            .filter_map(|(expression_id, local_type)| {
                if expression_id.owner != owner {
                    return None;
                }
                let expression = self.expression_nodes.get(expression_id)?;
                if expression_has_primitive_result_taint(
                    expression,
                    &error_nodes,
                    unknown_self_fields,
                    self.input.local_paths,
                    &tainted_bindings,
                ) {
                    return None;
                }
                Some((*expression_id, self.concrete_local_type(*local_type)?))
            })
            .collect();
        let binding_types: HashMap<BindingId, PrimTy> = self
            .binding_type_candidates
            .iter()
            .filter_map(|(binding, local_type)| {
                if !self.trusted_bindings.contains(binding) {
                    return None;
                }
                if !self.annotated_bindings.contains(binding) && tainted_bindings.contains(binding)
                {
                    return None;
                }
                Some((*binding, self.concrete_local_type(*local_type)?))
            })
            .collect();
        let mut builder = PartialTypeckResultsBuilder::new(owner);
        for (expression, ty) in expression_types {
            builder
                .record_expression_type(expression, ty)
                .expect("the body checker filters expression results by exact owner");
        }
        for (binding, ty) in binding_types {
            let Some(binding_node) = self.binding_nodes.get(&binding).copied() else {
                // BindingId carries no owner, so never publish its primitive
                // type without an owner-checked parameter or pattern node.
                continue;
            };
            match builder.record_binding_type(binding, binding_node, ty) {
                Ok(()) => {}
                Err(PartialTypeckResultsBuildError::OwnerMismatch(_)) => {
                    // A binding HIR witness from another owner is not a fact
                    // of this body's partial results.
                    continue;
                }
                Err(PartialTypeckResultsBuildError::BindingNodeMismatch { .. }) => {
                    // One owner-local binding index must identify one exact
                    // parameter or pattern node.
                    continue;
                }
            }
        }
        PrimitiveBodyTypeResults::from_partial_results(builder.finish())
    }

    fn record_expression_type(&self, expression: HirId, local_type: LocalType) {
        if expression.owner == self.input.body.owner {
            self.expression_type_candidates
                .borrow_mut()
                .insert(expression, local_type);
        }
    }

    fn check_block(&mut self, block: &Block<'hir>) -> Result<(), ()> {
        if let Some(nominal_def) = self.input.nominal_return_def {
            return self.check_block_nominal_expected(block, nominal_def);
        }
        if let Some(composite) = self.composite_return_type {
            return self.check_block_composite_expected(block, composite);
        }
        match self.input.return_type {
            Some(return_type) => self.check_block_expected(block, return_type),
            None => self.check_block_unit(block),
        }
    }

    /// A body checked against a nominal record return type: the
    /// statements check normally and the tail must be a pass-through —
    /// a path whose binding is the same record type. Constructed or
    /// mismatched tails gate for their own slices.
    fn check_block_nominal_expected(
        &mut self,
        block: &Block<'hir>,
        expected: sai_hir::DefId,
    ) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        let literal_floor = self.literal_variables.len();
        let Some(tail) = block.tail else {
            // A statement-only nominal block mirrors the composite
            // one: a direct `return` statement diverges, so the block
            // is `Never` and coerces to the nominal expectation.
            // `n = if c { return 0 } else { N(v: 2) }` — the diverging
            // branch carries no record value and needs none. Other
            // missing-tail shapes stay gated unless the statements
            // produced errors of their own, which must surface
            // instead of hiding behind the gate.
            let mut diverges = false;
            let error_floor = self.errors.len();
            for stmt in block.stmts {
                self.check_stmt(stmt)?;
                if let StmtKind::Expr(expression) = stmt.kind {
                    if let ExprKind::Return(_) = expression.kind {
                        diverges = true;
                    }
                }
            }
            if !diverges && !self.has_hard_errors_since(error_floor) {
                return Err(());
            }
            self.default_unresolved_literals(literal_floor);
            return Ok(());
        };
        for stmt in block.stmts {
            self.check_stmt(stmt)?;
        }
        // A `return` tail diverges for the same reason — `Never`
        // coerces to the nominal expectation — but its value still
        // checks against the function's return type through the
        // shared return path: `n = if c { return true } else { N(..) }`
        // in an `I32`-returning body must not pass silently.
        if let ExprKind::Return(value) = tail.kind {
            self.check_return(tail.hir_id, value)?;
            self.default_unresolved_literals(literal_floor);
            return Ok(());
        }
        self.validate_projection_bases_in(tail)?;
        let result = self.check_nominal_tail_expr(tail, expected);
        if result.is_ok() {
            self.default_unresolved_literals(literal_floor);
        }
        result
    }

    /// One tail expression checked against a nominal record return
    /// type: constructors of the same record check their field
    /// initializers, signature calls yielding the same record check
    /// their arguments, pass-through paths must bind the same record
    /// type, and `if`/`match`/nested-block tails check branch-,
    /// arm-, and recursion-wise. Everything else gates.
    fn check_nominal_tail_expr(
        &mut self,
        tail: &'hir Expr<'hir>,
        expected: sai_hir::DefId,
    ) -> Result<(), ()> {
        self.validate_projection_bases_in(tail)?;
        // An `if` tail checks branch-wise: both branches must yield
        // the record type, so each branch block recurses against the
        // same nominal expectation.
        if let ExprKind::If { cond, then, els } = tail.kind {
            return self.check_if_nominal_tail(cond, then, els, expected);
        }
        // A `match` tail checks arm-wise through the shared match
        // walk with the nominal expectation — scrutinee, patterns,
        // and exhaustiveness behave exactly as in composite bodies.
        if let ExprKind::Match {
            scrutinee,
            arms,
            source,
        } = tail.kind
        {
            return self
                .check_match_tail(scrutinee, arms, source, LocalType::Nominal(expected))
                .map(|_| ());
        }
        // A nested block tail recurses — `-> N { { N(v: 0) } }`.
        if let ExprKind::Index(base, index) = tail.kind {
            if let Ok(local_type) = self.check_builtin_index(base, index) {
                if matches!(local_type, LocalType::Nominal(def) if def == expected) {
                    self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                    return Ok(());
                }
            }
            return Err(());
        }
        if let ExprKind::Block(block) = tail.kind {
            return self.check_block_nominal_expected(block, expected);
        }
        // A constructor tail of the same record type checks its field
        // initializers like any construction site — `-> Point {
        // Point(x: 1, y: 2) }` is the construction slice's natural
        // return form.
        // A literal tail never has a nominal type — certain mismatch,
        // diagnosed rather than gated (spec 6.12.1: the annotation is
        // a coercion site).
        if let ExprKind::Lit(literal) = tail.kind {
            let kind = match literal {
                Lit::Int { .. } => PrimitiveLiteralKind::Integer,
                Lit::Float { .. } => PrimitiveLiteralKind::FloatingPoint,
                Lit::Bool(_) => PrimitiveLiteralKind::Bool,
                Lit::Byte(_) => PrimitiveLiteralKind::Byte,
                Lit::Char(_) => PrimitiveLiteralKind::Character,
                Lit::Str(_) | Lit::ByteStr(_) => {
                    self.errors.push(PrimitiveBodyError {
                        node: tail.hir_id,
                        kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                            expected,
                            found: NominalMismatchOperand::Scalar(ScalarType::Str),
                        },
                    });
                    self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                    return Ok(());
                }
            };
            self.errors.push(PrimitiveBodyError {
                node: tail.hir_id,
                kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                    expected,
                    found: NominalMismatchOperand::Literal(kind),
                },
            });
            self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
            return Ok(());
        }
        if let ExprKind::Call { args, base, .. } = tail.kind {
            if let Some(site) = self
                .input
                .record_constructor_sites
                .and_then(|sites| sites.get(&tail.hir_id))
                .filter(|site| site.def == expected)
                .cloned()
            {
                self.check_record_constructor_call(args, base, &site)?;
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                return Ok(());
            }
            // `-> Shape { Shape.Circle(1) }` — a tuple variant tail of
            // the same enum checks its payload arguments leaf-wise.
            if let Some((_def, payload)) = self
                .input
                .enum_tuple_variant_sites
                .and_then(|sites| sites.get(&tail.hir_id))
                .filter(|(def, _)| *def == expected)
                .cloned()
            {
                if base.is_some() {
                    return Err(());
                }
                if args.len() != payload.len() {
                    self.errors.push(PrimitiveBodyError {
                        node: tail.hir_id,
                        kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                            expected: payload.len(),
                            found: args.len(),
                        },
                    });
                }
                for (argument, primitive) in args.iter().zip(payload.iter()) {
                    if argument.name.is_some() {
                        return Err(());
                    }
                    self.check_constructor_leaf(argument.expr, primitive)?;
                }
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                return Ok(());
            }
            // `-> Shape { Shape.Circle(radius: 1) }` — a record variant
            // tail of the same enum checks its field initializers
            // leaf-wise.
            if let ExprKind::Call { args, base, .. } = tail.kind {
                if let Some((_def, fields)) = self
                    .input
                    .enum_record_variant_sites
                    .and_then(|sites| sites.get(&tail.hir_id))
                    .filter(|(def, _)| *def == expected)
                    .cloned()
                {
                    if base.is_some() {
                        return Err(());
                    }
                    self.check_record_variant_args(args, &fields)?;
                    self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                    return Ok(());
                }
            }
        }
        // `-> N { make() }` — a call tail whose resolved signature
        // yields the same record type checks its arguments like any
        // signature call; other call tails keep gating.
        if let ExprKind::Call { args, base, .. } = tail.kind {
            if base.is_none() {
                if let Some(signature) = self
                    .input
                    .call_signatures
                    .and_then(|signatures| signatures.get(&tail.hir_id))
                    .filter(|signature| {
                        matches!(
                            signature.output,
                            PrimitiveCallOutput::Record(def) if def == expected
                        )
                    })
                    .cloned()
                {
                    self.check_signature_call_args(tail, args, &signature)?;
                    self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                    return Ok(());
                }
            }
            // A call the kernel types exactly — a constructor of a
            // different nominal type or a primitive-returning function
            // — never yields the expectation: certain mismatch. The
            // call itself validated inside `check_direct_call`, so its
            // own errors survive; unsupported shapes still gate.
            if base.is_none()
                && let Ok(found) = self.check_direct_call(tail)
            {
                // A builtin nominal-returning method — `x.checked_add(1)`
                // — yields the expectation itself: the instantiation is
                // the receiver's own type, and the annotation-seeded
                // machinery owns the payload typing downstream.
                if found == LocalType::Nominal(expected) {
                    self.record_expression_type(tail.hir_id, found);
                    return Ok(());
                }
                // C-Never: a diverging call — `panic(msg)` or
                // `unreachable()` — coerces to the nominal expectation
                // exactly as it does to primitive ones.
                if found == LocalType::Concrete(PrimTy::Never) {
                    self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                    return Ok(());
                }
                let operand = match found {
                    // An error-typed call — `x.nosuch()` — already
                    // pushed its own diagnostic inside the call check;
                    // recovering here keeps it instead of cascading
                    // into a gate.
                    LocalType::Error(_) | LocalType::ErrorLiteralVariable(_) => return Ok(()),
                    LocalType::Nominal(def) => NominalMismatchOperand::Nominal(def),
                    LocalType::Concrete(primitive) => {
                        NominalMismatchOperand::Scalar(ScalarType::Primitive(primitive))
                    }
                    LocalType::Str => NominalMismatchOperand::Scalar(ScalarType::Str),
                    _ => return Err(()),
                };
                self.errors.push(PrimitiveBodyError {
                    node: tail.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                        expected,
                        found: operand,
                    },
                });
                return Ok(());
            }
            return Err(());
        }
        // A unit variant tail of the same enum — `-> Color { Color.Red
        // }` — types as the enum's nominal identity. Bare `None` paths
        // share the arm *only when keyed*: the scan enters them into
        // the same table by their own hir id, so the spelling makes no
        // difference — while an unkeyed path must still fall through to
        // the local-binding pass-through below.
        let bare_keyed_path = matches!(tail.kind, ExprKind::Path(_))
            && self
                .input
                .enum_unit_variant_sites
                .and_then(|sites| sites.get(&tail.hir_id))
                .is_some();
        if bare_keyed_path || matches!(tail.kind, ExprKind::Field { .. }) {
            let matches_expected = self
                .input
                .enum_unit_variant_sites
                .and_then(|sites| sites.get(&tail.hir_id))
                .copied()
                .is_some_and(|def| def == expected)
                // `-> I { make().inner }` — a record-typed projection
                // of the same nominal type passes through; the eager
                // base-chain validation already checked the base.
                || self
                    .input
                    .nominal_field_projections
                    .and_then(|fields| fields.get(&tail.hir_id))
                    .copied()
                    .is_some_and(|def| def == expected);
            if matches_expected {
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                return Ok(());
            }
            // A unit variant or projection of a different nominal type
            // is a certain mismatch — it never coerces.
            let found_nominal = self
                .input
                .enum_unit_variant_sites
                .and_then(|sites| sites.get(&tail.hir_id))
                .copied()
                .or_else(|| {
                    self.input
                        .nominal_field_projections
                        .and_then(|fields| fields.get(&tail.hir_id))
                        .copied()
                });
            if let Some(def) = found_nominal {
                self.errors.push(PrimitiveBodyError {
                    node: tail.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                        expected,
                        found: NominalMismatchOperand::Nominal(def),
                    },
                });
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                return Ok(());
            }
            return Err(());
        }
        let ExprKind::Path(path) = tail.kind else {
            return Err(());
        };
        // Type arguments on a value path are meaningless here — a
        // plain single-segment local binding carries no generics, so
        // `n<I32>` is not a pass-through.
        if path.root != PathRoot::Plain
            || path.segments.len() != 1
            || path.segments[0].args.is_some()
        {
            return Err(());
        }
        let Some(binding) = self.input.local_paths.get(&path.hir_id).copied() else {
            return Err(());
        };
        match self.known_bindings.get(&binding) {
            Some(LocalType::Nominal(def)) if *def == expected => {
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                Ok(())
            }
            // A binding whose type the kernel knows exactly never
            // coerces to the nominal expectation — certain mismatch.
            // Literal-inference variables stay gated: they could still
            // resolve, and blame needs the resolution.
            Some(LocalType::Concrete(primitive)) => {
                self.errors.push(PrimitiveBodyError {
                    node: tail.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                        expected,
                        found: NominalMismatchOperand::Scalar(ScalarType::Primitive(*primitive)),
                    },
                });
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                Ok(())
            }
            Some(LocalType::Str) => {
                self.errors.push(PrimitiveBodyError {
                    node: tail.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                        expected,
                        found: NominalMismatchOperand::Scalar(ScalarType::Str),
                    },
                });
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                Ok(())
            }
            Some(LocalType::Nominal(other)) => {
                self.errors.push(PrimitiveBodyError {
                    node: tail.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                        expected,
                        found: NominalMismatchOperand::Nominal(*other),
                    },
                });
                self.record_expression_type(tail.hir_id, LocalType::Nominal(expected));
                Ok(())
            }
            _ => Err(()),
        }
    }

    /// An `if` tail checked against a nominal record return type
    /// branch-wise (spec 6.25.2): both branches must yield the record
    /// type, so each branch block checks against the same expectation
    /// and `else if` chains recurse. An `if` without `else` is
    /// `()`-typed and stays gated.
    fn check_if_nominal_tail(
        &mut self,
        condition: &'hir Expr<'hir>,
        then: &'hir Block<'hir>,
        els: Option<&'hir Expr<'hir>>,
        expected: sai_hir::DefId,
    ) -> Result<(), ()> {
        let Some(els) = els else {
            return Err(());
        };
        self.check_if_condition(condition)?;
        self.check_block_nominal_expected(then, expected)?;
        match els.kind {
            ExprKind::Block(block) => self.check_block_nominal_expected(block, expected),
            ExprKind::If { cond, then, els } => {
                self.check_if_nominal_tail(cond, then, els, expected)
            }
            _ => Err(()),
        }
    }

    /// A body checked against a composite tuple/array return type: the
    /// statements check normally and the tail must be a composite literal
    /// whose elements check against the shape elementwise. Non-literal
    /// composite tails and `return` statements are later slices.
    fn check_block_composite_expected(
        &mut self,
        block: &Block<'hir>,
        expected: LocalType,
    ) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        let literal_floor = self.literal_variables.len();
        let Some(tail) = block.tail else {
            // A statement-only composite body mirrors the primitive one
            // exactly: a diverging statement makes the block `Never`,
            // which coerces; a certainly-falling-through block is
            // missing its value tail — a certain mismatch rendering the
            // composite shape. Possibly-diverging shapes stay gated
            // unless the statements produced errors of their own, which
            // must surface instead of hiding behind the gate.
            let mut diverges = false;
            let mut maybe_diverges = false;
            let error_floor = self.errors.len();
            for stmt in block.stmts {
                self.check_stmt(stmt)?;
                if let StmtKind::Expr(expression) = stmt.kind {
                    match expression.kind {
                        ExprKind::Return(_) => diverges = true,
                        ExprKind::If { els: Some(_), .. } | ExprKind::Match { .. } => {
                            if expr_diverges(expression) {
                                diverges = true;
                            } else {
                                maybe_diverges = true;
                            }
                        }
                        ExprKind::Loop {
                            source: LoopSource::Loop,
                            ..
                        } => {
                            if expr_diverges(expression) {
                                diverges = true;
                            } else {
                                maybe_diverges = true;
                            }
                        }
                        ExprKind::Break { .. } | ExprKind::Continue { .. } => maybe_diverges = true,
                        _ => {}
                    }
                }
            }
            if !diverges {
                if maybe_diverges && !self.has_hard_errors_since(error_floor) {
                    return Err(());
                }
                if !maybe_diverges {
                    let Some(tree) = self.composite_shape_tree(expected) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: block
                            .stmts
                            .last()
                            .map(|stmt| stmt.hir_id)
                            .unwrap_or(block.hir_id),
                        kind: PrimitiveBodyErrorKind::MissingCompositeBlockTail { expected: tree },
                    });
                }
            }
            self.default_unresolved_literals(literal_floor);
            return Ok(());
        };
        for stmt in block.stmts {
            self.check_stmt(stmt)?;
        }
        self.validate_projection_bases_in(tail)?;
        self.check_composite_expr_expected(tail, expected)?;
        self.default_unresolved_literals(literal_floor);
        Ok(())
    }

    /// One expression checked against a composite shape: tuple and array
    /// literals check elementwise, `if`/`match` tails check branch- and
    /// arm-wise, nested blocks recurse, and anything else synthesizes
    /// first and unifies with the shape leaf-wise. Scalar syntheses stay
    /// gated for their own slice.
    fn check_composite_expr_expected(
        &mut self,
        expression: &'hir Expr<'hir>,
        expected: LocalType,
    ) -> Result<(), ()> {
        self.validate_projection_bases_in(expression)?;
        if matches!(expression.kind, ExprKind::Tuple(_) | ExprKind::Array(_)) {
            return self.check_composite_literal_value(expression, expected);
        }
        match expression.kind {
            ExprKind::If { cond, then, els } => {
                self.check_if_composite_tail(cond, then, els, expected)
            }
            ExprKind::Match {
                scrutinee,
                arms,
                source,
            } => self
                .check_match_tail(scrutinee, arms, source, expected)
                .map(|_| ()),
            ExprKind::Block(block) => self.check_block_composite_expected(block, expected),
            // A `return` tail diverges, so the tail itself coerces to
            // anything; the return value checks against the composite
            // shape like a return statement in statement position. A
            // bare `return` at a composite return type is a certain
            // mismatch whose diagnostic needs composite type display —
            // it stays gated with that slice.
            ExprKind::Return(Some(value)) => self.check_composite_expr_expected(value, expected),
            // A `loop` tail at a composite expectation seeds `β` with
            // the shape itself (§6.16.1: `β = X` under a known expected
            // type): every `break v` checks `v` against the shape
            // leaf-wise, and the loop's result type is the shape by
            // construction.
            ExprKind::Loop {
                body,
                label,
                source,
            } => {
                if source != LoopSource::Loop {
                    return Err(());
                }
                let LocalType::Composite(composite) = expected else {
                    return Err(());
                };
                self.check_loop_value(
                    expression.hir_id,
                    body,
                    label,
                    LoopBreakState::Composite(composite),
                )?;
                Ok(())
            }
            _ => {
                // A non-literal composite expression (a binding path or a
                // projection yielding a composite) synthesizes first,
                // then unifies with the shape leaf-wise. A synthesis
                // that types exactly as a scalar or literal never
                // coerces to the composite expectation — that is a
                // certain mismatch, not a gate.
                let synthesized = self.check_initializer_value(expression, None)?.local_type;
                if matches!(synthesized, LocalType::Composite(_) | LocalType::Error(_)) {
                    return self.unify_composite_element(synthesized, expected, expression.hir_id);
                }
                // A literal names its literal kind — `true` is a Bool
                // literal, not the `Bool` type — matching how literals
                // report against primitive and nominal expectations.
                let operand = if let ExprKind::Lit(literal) = expression.kind {
                    CompositeMismatchOperand::Literal(scalar_literal_kind(literal))
                } else {
                    let Some(operand) = self.composite_mismatch_operand(synthesized) else {
                        return Err(());
                    };
                    operand
                };
                let Some(tree) = self.composite_shape_tree(expected) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::CompositeTypeMismatch {
                        expected: tree,
                        found: operand,
                    },
                });
                Ok(())
            }
        }
    }

    /// An `if` tail checked against a composite shape branch-wise (spec
    /// 6.25.2): both branches must yield the composite type, so each
    /// branch block checks against the same shape and `else if` chains
    /// recurse. An `if` without `else` is `()`-typed and stays gated.
    fn check_if_composite_tail(
        &mut self,
        condition: &'hir Expr<'hir>,
        then: &'hir Block<'hir>,
        els: Option<&'hir Expr<'hir>>,
        expected: LocalType,
    ) -> Result<(), ()> {
        let Some(els) = els else {
            return Err(());
        };
        self.check_if_condition(condition)?;
        self.check_block_composite_expected(then, expected)?;
        match els.kind {
            ExprKind::Block(block) => self.check_block_composite_expected(block, expected),
            ExprKind::If { cond, then, els } => {
                self.check_if_composite_tail(cond, then, els, expected)
            }
            _ => Err(()),
        }
    }

    /// A composite literal checked against a composite shape elementwise
    /// (spec 6.3.1): tuple arity and array length are part of the type, so
    /// a count mismatch is a type mismatch — the shared prefix still
    /// checks elementwise and extra elements check in inference positions
    /// so their own errors surface alongside.
    fn check_composite_literal_value(
        &mut self,
        expression: &'hir Expr<'hir>,
        expected: LocalType,
    ) -> Result<(), ()> {
        let LocalType::Composite(index) = expected else {
            return Err(());
        };
        let Some(composite) = self.composite_types.get(index).cloned() else {
            return Err(());
        };
        match (expression.kind, composite) {
            (ExprKind::Tuple(elements), CompositeType::Tuple(shape_elements)) => {
                if elements.len() != shape_elements.len() {
                    self.errors.push(PrimitiveBodyError {
                        node: expression.hir_id,
                        kind: PrimitiveBodyErrorKind::CompositeArityMismatch {
                            tuple: true,
                            expected: shape_elements.len(),
                            found: elements.len(),
                        },
                    });
                }
                for (element, element_type) in elements.iter().zip(shape_elements.iter()) {
                    self.check_value_against_local_type(element, *element_type)?;
                }
                if elements.len() > shape_elements.len() {
                    for element in elements[shape_elements.len()..].iter() {
                        let _ = self.check_initializer_value(element, None);
                    }
                }
                Ok(())
            }
            (ExprKind::Array(elements), CompositeType::Array { elem, len }) => {
                if elements.len() != len {
                    self.errors.push(PrimitiveBodyError {
                        node: expression.hir_id,
                        kind: PrimitiveBodyErrorKind::CompositeArityMismatch {
                            tuple: false,
                            expected: len,
                            found: elements.len(),
                        },
                    });
                }
                for element in elements.iter() {
                    self.check_value_against_local_type(element, elem)?;
                }
                Ok(())
            }
            (ExprKind::Tuple(elements), CompositeType::Array { .. })
            | (ExprKind::Array(elements), CompositeType::Tuple(_)) => {
                // A composite literal never coerces across the tuple/array
                // boundary, so the shape mismatch is a definitive type
                // error; the elements still check so leaf errors inside
                // them surface.
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::CompositeShapeMismatch {
                        expected_tuple: !matches!(expression.kind, ExprKind::Tuple(_)),
                    },
                });
                if matches!(expression.kind, ExprKind::Array(_)) {
                    // Array elements unify with each other regardless of
                    // the mismatched context, so the recovery keeps the
                    // cross-element unification (`[x, 300]` at `x: U8`
                    // still range-checks the literal against the anchor).
                    let _ = self.check_array_literal_elements(elements);
                } else {
                    // Tuple elements are heterogeneous, so each checks in
                    // its own inference position.
                    for element in elements.iter() {
                        let _ = self.check_initializer_value(element, None);
                    }
                }
                Ok(())
            }
            _ => Err(()),
        }
    }

    /// One composite element checked against its shape type: primitive
    /// leaves check with the primitive expectation (literal resolution
    /// included) and nested composites recurse.
    fn check_value_against_local_type(
        &mut self,
        expression: &'hir Expr<'hir>,
        local_type: LocalType,
    ) -> Result<(), ()> {
        match local_type {
            LocalType::Concrete(primitive) => {
                // A plain path to a composite binding can never coerce to
                // the primitive leaf — the mismatch is certain, and it
                // reports here instead of gating the body.
                if let Some(binding) = self.plain_local_path_binding(expression) {
                    if let Some(LocalType::Composite(index)) = self.known_bindings.get(&binding) {
                        let tuple = matches!(
                            self.composite_types.get(*index),
                            Some(CompositeType::Tuple(_))
                        );
                        self.errors.push(PrimitiveBodyError {
                            node: expression.hir_id,
                            kind: PrimitiveBodyErrorKind::CompositeLiteralAgainstPrimitive {
                                expected: primitive,
                                tuple,
                            },
                        });
                        return Ok(());
                    }
                }
                // The synthesized element type still unifies with the
                // leaf expectation: bare literals come back as inference
                // variables that must resolve against it (range checks
                // included), and concrete mismatches report here.
                let synthesized = self.check_expr_value(expression, primitive)?;
                self.check_annotated_path(synthesized, primitive, expression.hir_id)?;
                Ok(())
            }
            LocalType::LiteralVariable(_) | LocalType::ErrorLiteralVariable(_) => {
                // Inference-position leaves (composite constructions keep
                // their literals as variables): the element synthesizes,
                // then unifies with the variable leaf — concrete elements
                // resolve it, variable elements join the group.
                let synthesized = self.check_initializer_value(expression, None)?.local_type;
                self.unify_composite_element(synthesized, local_type, expression.hir_id)
            }
            LocalType::Composite(_) => {
                if matches!(expression.kind, ExprKind::Tuple(_) | ExprKind::Array(_)) {
                    self.check_composite_literal_value(expression, local_type)
                } else {
                    // A non-literal element (a path or projection of
                    // composite type) synthesizes first, then unifies
                    // with the shape leaf-wise so literal variables
                    // inside it still resolve (`let pair = (x, 1)` in
                    // `(pair, y)` at `((I32, I64), Bool)`).
                    let synthesized = self.check_initializer_value(expression, None)?.local_type;
                    self.unify_composite_element(synthesized, local_type, expression.hir_id)
                }
            }
            LocalType::Str => {
                self.check_str_annotated_initializer(expression)?;
                Ok(())
            }
            LocalType::Nominal(def) => {
                // Keyed unit variants arrive as either spelling — the
                // bare prelude path `None` or the qualified field
                // expression `Option.None` / `State.On`. The scan keys
                // both by their own hir id, so the leaf accepts either
                // shape identically.
                if matches!(expression.kind, ExprKind::Path(_) | ExprKind::Field { .. }) {
                    if let Some(variant_def) = self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&expression.hir_id))
                        .copied()
                    {
                        if variant_def != def {
                            return Err(());
                        }
                        self.record_expression_type(expression.hir_id, local_type);
                        return Ok(());
                    }
                }
                let synthesized = match expression.kind {
                    ExprKind::Path(_) => self.check_local_path(expression)?,
                    ExprKind::Call { .. } => self.check_direct_call(expression)?,
                    _ => return Err(()),
                };
                if synthesized != local_type {
                    return Err(());
                }
                self.record_expression_type(expression.hir_id, synthesized);
                Ok(())
            }
            _ => Err(()),
        }
    }

    /// Rebuilds the driver-facing tree of an interned composite shape
    /// for diagnostic display. Leaves must be concrete primitives or `Str` —
    /// driver-projected shapes always are; anything else (a literal
    /// variable inside a body-constructed composite) has no certain
    /// display and stays gated.
    fn composite_shape_tree(&self, local_type: LocalType) -> Option<CompositeBindingShape> {
        match local_type {
            LocalType::Concrete(primitive) => Some(CompositeBindingShape::Primitive(primitive)),
            LocalType::Str => Some(CompositeBindingShape::Str),
            LocalType::Composite(index) => match self.composite_types.get(index)? {
                CompositeType::Tuple(elements) => elements
                    .iter()
                    .map(|element| self.composite_shape_tree(*element))
                    .collect::<Option<Vec<_>>>()
                    .map(CompositeBindingShape::Tuple),
                CompositeType::Array { elem, len } => Some(CompositeBindingShape::Array {
                    elem: Box::new(self.composite_shape_tree(*elem)?),
                    len: *len,
                }),
            },
            _ => None,
        }
    }

    /// Classifies an exactly typed non-composite synthesis into the
    /// operand a composite mismatch names: literals name their kind
    /// (unresolved variables fall back to the literal family, matching
    /// the scalar mismatch paths), concrete scalars and `Str` name
    /// their type.
    /// The found-side operand for a destructuring pattern mismatch:
    /// like the composite-expectation operand, plus composite values
    /// of the opposite kind (arrays at tuple patterns, tuples at slice
    /// patterns) display through their reconstructed shape tree.
    fn pattern_mismatch_operand(&self, local_type: LocalType) -> Option<CompositeMismatchOperand> {
        if let Some(tree) = self.pattern_shape_tree(local_type) {
            return Some(CompositeMismatchOperand::Composite(tree));
        }
        self.composite_mismatch_operand(local_type)
    }

    /// The composite shape tree a destructuring pattern mismatch
    /// displays, like `composite_shape_tree` except literal-variable
    /// leaves fall back to the type they would default to — an
    /// unconstrained integer literal leaf displays as `I64`, matching
    /// the literal-mismatch diagnostics' expectations (the variable
    /// itself is never mutated for display).
    fn pattern_shape_tree(&self, local_type: LocalType) -> Option<CompositeBindingShape> {
        match local_type {
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let variable = self.literal_variables.get(id)?;
                Some(CompositeBindingShape::Primitive(
                    variable
                        .resolved
                        .unwrap_or_else(|| literal_variable_default_type(variable.kind)),
                ))
            }
            LocalType::Concrete(_) | LocalType::Str => self.composite_shape_tree(local_type),
            LocalType::Composite(index) => match self.composite_types.get(index)? {
                CompositeType::Tuple(elements) => elements
                    .iter()
                    .map(|element| self.pattern_shape_tree(*element))
                    .collect::<Option<Vec<_>>>()
                    .map(CompositeBindingShape::Tuple),
                CompositeType::Array { elem, len } => Some(CompositeBindingShape::Array {
                    elem: Box::new(self.pattern_shape_tree(*elem)?),
                    len: *len,
                }),
            },
            _ => None,
        }
    }

    fn composite_mismatch_operand(
        &self,
        local_type: LocalType,
    ) -> Option<CompositeMismatchOperand> {
        match local_type {
            LocalType::Concrete(primitive) => Some(CompositeMismatchOperand::Scalar(
                ScalarType::Primitive(primitive),
            )),
            LocalType::Str => Some(CompositeMismatchOperand::Scalar(ScalarType::Str)),
            LocalType::Nominal(def) => Some(CompositeMismatchOperand::Nominal(def)),
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let variable = self.literal_variables.get(id)?;
                Some(match variable.resolved {
                    Some(primitive) => {
                        CompositeMismatchOperand::Scalar(ScalarType::Primitive(primitive))
                    }
                    None => CompositeMismatchOperand::Literal(ScalarLiteralKind::Primitive(
                        variable.kind,
                    )),
                })
            }
            _ => None,
        }
    }

    /// A synthesized composite element type unified against its shape
    /// type leaf-wise (spec 6.3.1): leaves go through the annotated-path
    /// coercion so literal variables resolve and concrete mismatches
    /// report, composite structure recurses with arity/length/shape
    /// diagnostics, and error-typed elements are accepted without a
    /// cascade. Scalar elements where the shape expects a composite
    /// stay gated for their own slice.
    fn unify_composite_element(
        &mut self,
        synthesized: LocalType,
        expected: LocalType,
        node: HirId,
    ) -> Result<(), ()> {
        match expected {
            LocalType::Concrete(primitive) => match synthesized {
                LocalType::Composite(index) => {
                    let tuple = matches!(
                        self.composite_types.get(index),
                        Some(CompositeType::Tuple(_))
                    );
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::CompositeLiteralAgainstPrimitive {
                            expected: primitive,
                            tuple,
                        },
                    });
                    Ok(())
                }
                other => self.check_annotated_path(other, primitive, node),
            },
            LocalType::Str => match synthesized {
                LocalType::Str | LocalType::Error(_) => Ok(()),
                LocalType::Concrete(found) => {
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                    });
                    Ok(())
                }
                LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                    let kind = self
                        .literal_variables
                        .get(id)
                        .map(|variable| variable.kind)
                        .unwrap_or(PrimitiveLiteralKind::Integer);
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarLiteralKind::Primitive(kind),
                        },
                    });
                    Ok(())
                }
                _ => Err(()),
            },
            // An inference-position leaf (a composite built without an
            // annotation keeps its literals as variables): concrete right
            // sides resolve the variable like an annotated coercion, and
            // variable right sides join the group like scalar `x = y`
            // assignments — `var t = (x, 1); t = (x, 2)` joins the two
            // element literals into one inference group.
            expected_variable @ (LocalType::LiteralVariable(id)
            | LocalType::ErrorLiteralVariable(id)) => match synthesized {
                LocalType::Error(_) => Ok(()),
                LocalType::Concrete(found) => match self.literal_variable_group_type(id) {
                    Some(expected) => {
                        self.check_annotated_path(LocalType::Concrete(found), expected, node)
                    }
                    None => self.check_annotated_path(expected_variable, found, node),
                },
                LocalType::LiteralVariable(other) | LocalType::ErrorLiteralVariable(other) => {
                    match (
                        self.literal_variable_group_type(id),
                        self.literal_variable_group_type(other),
                    ) {
                        (Some(expected), Some(found)) => {
                            self.check_annotated_path(LocalType::Concrete(found), expected, node)?;
                        }
                        (Some(expected), None) => {
                            self.check_annotated_path(
                                LocalType::LiteralVariable(other),
                                expected,
                                node,
                            )?;
                        }
                        (None, Some(found)) => {
                            self.check_annotated_path(expected_variable, found, node)?;
                        }
                        (None, None) => {
                            if self.literal_variable_group_root(id)
                                != self.literal_variable_group_root(other)
                            {
                                let (Some(kind), Some(other_kind)) = (
                                    self.literal_variables.get(id).map(|variable| variable.kind),
                                    self.literal_variables
                                        .get(other)
                                        .map(|variable| variable.kind),
                                ) else {
                                    return Err(());
                                };
                                if kind != other_kind {
                                    self.errors.push(PrimitiveBodyError {
                                        node,
                                        kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                            expected: literal_variable_default_type(kind),
                                            found: other_kind,
                                        },
                                    });
                                } else {
                                    self.merge_literal_variables(id, other)?;
                                }
                            }
                        }
                    }
                    Ok(())
                }
                _ => Err(()),
            },
            LocalType::Composite(expected_index) => match synthesized {
                LocalType::Error(_) => Ok(()),
                LocalType::Composite(synthesized_index) => {
                    let Some(shape) = self.composite_types.get(expected_index).cloned() else {
                        return Err(());
                    };
                    let Some(actual) = self.composite_types.get(synthesized_index).cloned() else {
                        return Err(());
                    };
                    match (actual, shape) {
                        (
                            CompositeType::Tuple(found_elements),
                            CompositeType::Tuple(expected_elements),
                        ) => {
                            if found_elements.len() != expected_elements.len() {
                                self.errors.push(PrimitiveBodyError {
                                    node,
                                    kind: PrimitiveBodyErrorKind::CompositeArityMismatch {
                                        tuple: true,
                                        expected: expected_elements.len(),
                                        found: found_elements.len(),
                                    },
                                });
                            }
                            for (found, expected) in
                                found_elements.iter().zip(expected_elements.iter())
                            {
                                self.unify_composite_element(*found, *expected, node)?;
                            }
                            Ok(())
                        }
                        (
                            CompositeType::Array {
                                elem: found_elem,
                                len: found_len,
                            },
                            CompositeType::Array {
                                elem: expected_elem,
                                len: expected_len,
                            },
                        ) => {
                            if found_len != expected_len {
                                self.errors.push(PrimitiveBodyError {
                                    node,
                                    kind: PrimitiveBodyErrorKind::CompositeArityMismatch {
                                        tuple: false,
                                        expected: expected_len,
                                        found: found_len,
                                    },
                                });
                            }
                            self.unify_composite_element(found_elem, expected_elem, node)
                        }
                        (_, shape) => {
                            self.errors.push(PrimitiveBodyError {
                                node,
                                kind: PrimitiveBodyErrorKind::CompositeShapeMismatch {
                                    expected_tuple: matches!(shape, CompositeType::Tuple(_)),
                                },
                            });
                            Ok(())
                        }
                    }
                }
                // A nominal value never coerces to the composite shape:
                // the mismatch is certain, and it reports with both
                // sides displayed like the tail-position check does.
                LocalType::Nominal(def) => {
                    let expected = LocalType::Composite(expected_index);
                    let Some(tree) = self.composite_shape_tree(expected) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::CompositeTypeMismatch {
                            expected: tree,
                            found: CompositeMismatchOperand::Nominal(def),
                        },
                    });
                    Ok(())
                }
                _ => Err(()),
            },
            LocalType::Nominal(expected_def) => match synthesized {
                LocalType::Nominal(found_def) if found_def == expected_def => Ok(()),
                LocalType::Nominal(found_def) => {
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                            expected: expected_def,
                            found: NominalMismatchOperand::Nominal(found_def),
                        },
                    });
                    Ok(())
                }
                _ => Err(()),
            },
            _ => Err(()),
        }
    }

    /// A body block checked against `()`: statement-position values and a
    /// value tail discard their results (spec 6.11.1/6.25.2), so the tail
    /// is synthesized without an expectation and any type is accepted.
    /// `if`/`match` tails fall to the driver-level validators until
    /// branch-wise unit checking lands here.
    fn check_block_unit(&mut self, block: &Block<'hir>) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        let literal_floor = self.literal_variables.len();
        for stmt in block.stmts {
            self.check_stmt(stmt)?;
        }
        let Some(tail) = block.tail else {
            self.default_unresolved_literals(literal_floor);
            return Ok(());
        };
        self.validate_projection_bases_in(tail)?;
        self.check_unit_tail_expression(tail)?;
        self.default_unresolved_literals(literal_floor);
        Ok(())
    }

    /// One discarding tail in unit mode: the unit literal trivially
    /// checks, `if`/`match` expressions check branch-wise (spec 6.25.2 —
    /// no cross-branch unification), and everything else synthesizes
    /// without an expectation so any resulting type is accepted.
    fn check_unit_tail_expression(&mut self, tail: &'hir Expr<'hir>) -> Result<(), ()> {
        if matches!(tail.kind, ExprKind::Tuple(elements) if elements.is_empty()) {
            return Ok(());
        }
        match tail.kind {
            ExprKind::Match {
                scrutinee,
                arms,
                source,
            } => self.check_unit_match_tail(scrutinee, arms, source),
            ExprKind::If { cond, then, els } => {
                self.check_if_condition(cond)?;
                self.check_block_unit(then)?;
                match els {
                    None => Ok(()),
                    Some(els) => self.check_unit_if_else_tail(els),
                }
            }
            // A nested block tail in unit mode checks as a unit block
            // of its own — statements and the discarding tail validate
            // in source order, so projection-base validation inside the
            // block constrains inference literals before the outer
            // block's literal defaulting runs.
            ExprKind::Block(block) => self.check_block_unit(block),
            ExprKind::Loop {
                body,
                label,
                source,
            } => {
                // `loop`/`while` are `()`-typed or diverging, so they check
                // in place like a statement-position loop.
                self.check_loop_stmt(tail.hir_id, body, label, source)
            }
            ExprKind::Break { label, value } => self.check_break(tail.hir_id, label, value),
            ExprKind::Continue { label } => self.check_continue(tail.hir_id, label),
            ExprKind::Return(value) => self.check_return(tail.hir_id, value),
            _ => {
                if self.check_unit_output_call(tail)? {
                    return Ok(());
                }
                let check = self.check_initializer_value(tail, None)?;
                self.record_expression_type(tail.hir_id, check.local_type);
                Ok(())
            }
        }
    }

    /// `else`/`else if` chains in a unit tail: `else if` nests the same
    /// branch-wise unit checking; anything else gates.
    fn check_unit_if_else_tail(&mut self, els: &'hir Expr<'hir>) -> Result<(), ()> {
        match els.kind {
            ExprKind::Block(block) => self.check_block_unit(block),
            ExprKind::If { cond, then, els } => {
                self.check_if_condition(cond)?;
                self.check_block_unit(then)?;
                match els {
                    None => Ok(()),
                    Some(els) => self.check_unit_if_else_tail(els),
                }
            }
            _ => Err(()),
        }
    }

    /// Unit-position `match` tail: the scrutinee, patterns, guards, and
    /// exhaustiveness mirror `check_match_tail`, but every arm body
    /// discards against `()` (spec 6.25.2) — block bodies are unit-mode
    /// blocks and bare bodies synthesize without an expectation, so any
    /// resulting type is accepted.
    fn check_unit_match_tail(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        source: MatchSource,
    ) -> Result<(), ()> {
        if source == MatchSource::ForLoop {
            return self.check_range_for_loop(scrutinee, arms);
        }
        // `if let`/`while let` desugar to spec-equivalent matches
        // (spec 6.14.2): the arm and scrutinee checking is
        // source-agnostic, so all three sources admit alike.
        if !matches!(
            source,
            MatchSource::Normal | MatchSource::IfLet | MatchSource::WhileLet
        ) {
            return Err(());
        }
        if let Some(enum_def) = self.enum_scrutinee_def(scrutinee) {
            return self
                .check_enum_match_arms(scrutinee, arms, enum_def, EnumMatchMode::Unit)
                .map(|_| ());
        }
        let scrutinee_type = if matches!(scrutinee.kind, ExprKind::Call { .. }) {
            // A signed direct call scrutinee types through the call
            // walk: nominal outputs take the enum arm checking,
            // primitive outputs drive the pattern checking below.
            match self.check_direct_call(scrutinee) {
                Ok(LocalType::Nominal(enum_def)) => {
                    return self
                        .check_enum_match_arms(scrutinee, arms, enum_def, EnumMatchMode::Unit)
                        .map(|_| ());
                }
                Ok(LocalType::Concrete(primitive)) => primitive,
                _ => return Err(()),
            }
        } else {
            self.check_primitive_match_scrutinee(scrutinee, arms)?
        };
        let mut catch_all = false;
        let mut bool_cover = (false, false);
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        for arm in arms {
            // A synthesized `_` arm — the `if let`/`while let` desugar's
            // fallback — is never diagnosed: an irrefutable user pattern
            // would otherwise report on code the user did not write
            // (spec 6.14.2 warns on the condition pattern instead, a
            // separate slice).
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                if let PatKind::Binding {
                    mode: BindingMode::Value,
                    binding,
                    sub: None,
                    ..
                } = arm.pat.kind
                {
                    arm_binding = Some((
                        binding,
                        self.known_bindings
                            .insert(binding, LocalType::Concrete(scrutinee_type)),
                    ));
                }
                let body_result = self.check_unit_match_arm_body(arm.body);
                self.restore_arm_binding(&mut arm_binding);
                body_result?;
                continue;
            }
            self.check_match_arm_pattern(
                arm,
                scrutinee_type,
                &mut catch_all,
                &mut bool_cover,
                &mut arm_binding,
            )?;
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| self.check_unit_match_arm_body(arm.body));
            self.restore_arm_binding(&mut arm_binding);
            body_result?;
        }
        if !catch_all
            && !(scrutinee_type == PrimTy::Bool && bool_cover == (true, true))
            && !integer_patterns_cover_domain(arms, scrutinee_type)
        {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(())
    }

    /// One arm body in a unit-position match: block bodies check as
    /// unit-mode blocks; bare bodies discard through the expectation-free
    /// synthesis, recording the resulting type when there is one.
    fn check_unit_match_arm_body(&mut self, body: &'hir Expr<'hir>) -> Result<(), ()> {
        if let ExprKind::Block(block) = body.kind {
            return self.check_block_unit(block);
        }
        // Bare arm bodies discard exactly like unit tails, so nested
        // `if`/`match` expressions check branch-wise instead of gating in
        // the initializer synthesis.
        self.check_unit_tail_expression(body)
    }

    fn check_block_expected(&mut self, block: &Block<'hir>, expected: PrimTy) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        // Only literals created inside this block may be defaulted here:
        // outer literal variables can still be constrained by sibling
        // branches or the outer tail after this block returns.
        let literal_floor = self.literal_variables.len();

        let Some(tail) = block.tail else {
            // A statement-only block evaluates to `()` (spec 6.25.2),
            // which never coerces to the primitive expectation — the
            // body is missing its value tail. The statements still
            // check so their own errors surface alongside the mismatch.
            // A direct `return` statement diverges first, so the block
            // is `Never` and coerces instead; other possibly-diverging
            // statements (`if`/`match`/`loop`/`break`/`continue`) need
            // divergence analysis and stay gated rather than risking a
            // wrong mismatch on a valid body.
            let mut diverges = false;
            let mut maybe_diverges = false;
            let error_floor = self.errors.len();
            for stmt in block.stmts {
                self.check_stmt(stmt)?;
                if let StmtKind::Expr(expression) = stmt.kind {
                    match expression.kind {
                        ExprKind::Return(_) => diverges = true,
                        // `while` loops and `if`s without `else` always
                        // fall through, so they never diverge; only
                        // two-sided `if`s, `match`es, bare `loop`s and
                        // direct `break`/`continue` can.
                        ExprKind::If { els: Some(_), .. } | ExprKind::Match { .. } => {
                            if expr_diverges(expression) {
                                diverges = true;
                            } else {
                                maybe_diverges = true;
                            }
                        }
                        ExprKind::Loop {
                            source: LoopSource::Loop,
                            ..
                        } => {
                            if expr_diverges(expression) {
                                diverges = true;
                            } else {
                                maybe_diverges = true;
                            }
                        }
                        ExprKind::Break { .. } | ExprKind::Continue { .. } => maybe_diverges = true,
                        _ => {}
                    }
                }
            }
            if !diverges {
                // Errors the statements produced are real regardless of
                // the divergence question — they must surface instead of
                // hiding behind the uncertainty gate.
                if maybe_diverges && !self.has_hard_errors_since(error_floor) {
                    return Err(());
                }
                if !maybe_diverges {
                    self.errors.push(PrimitiveBodyError {
                        node: block
                            .stmts
                            .last()
                            .map(|stmt| stmt.hir_id)
                            .unwrap_or(block.hir_id),
                        kind: PrimitiveBodyErrorKind::MissingBlockTail { expected },
                    });
                }
            }
            self.default_unresolved_literals(literal_floor);
            return Ok(());
        };
        let is_supported_field_tail = matches!(tail.kind, ExprKind::Field { .. })
            && self
                .input
                .self_field_projections
                .is_some_and(|fields| fields.contains_key(&tail.hir_id))
            || matches!(tail.kind, ExprKind::Field { .. })
                && self
                    .input
                    .unknown_self_fields
                    .is_some_and(|fields| fields.contains(&tail.hir_id))
            // A keyed unit-variant tail (`Option.None`) synthesizes its
            // enum's nominal identity in value positions — the primitive
            // expectation then diagnoses the mismatch exactly like a
            // keyed bare `None` path does.
            || matches!(tail.kind, ExprKind::Field { .. })
                && self
                    .input
                    .enum_unit_variant_sites
                    .is_some_and(|sites| sites.contains_key(&tail.hir_id));
        let is_supported_call_tail = matches!(tail.kind, ExprKind::Call { base: None, .. })
            && self
                .input
                .call_signatures
                .is_some_and(|signatures| signatures.contains_key(&tail.hir_id))
            // Method-shaped tails admit shallowly at any chain depth —
            // `x.abs()` or `x.abs().signum()` alike: the builtin
            // dispatch validates the receiver chain link by link, and
            // non-primitive receivers route to the signature-driven
            // paths exactly as in value positions.
            || matches!(tail.kind, ExprKind::Call { callee, base: None, .. }
                if matches!(callee.kind, ExprKind::Field { args: None, .. }));
        let is_supported_unary_tail = match tail.kind {
            ExprKind::Unary(operator, operand)
                if matches!(operator, UnOp::Neg | UnOp::BitNot | UnOp::Not) =>
            {
                self.unary_tail_operand_is_admissible(operator, operand)
            }
            _ => false,
        };
        let is_supported_binary_tail = matches!(tail.kind, ExprKind::Binary(..));
        let is_supported_literal_tail = matches!(tail.kind, ExprKind::Lit(literal) if primitive_literal_kind(literal).is_some());
        let is_supported_if_tail = matches!(tail.kind, ExprKind::If { els: Some(_), .. });
        // `if let`/`while let` desugar to spec-equivalent matches (spec
        // 6.14.2): tail admission is source-agnostic.
        let is_supported_match_tail = matches!(
            tail.kind,
            ExprKind::Match {
                source: MatchSource::Normal | MatchSource::IfLet | MatchSource::WhileLet,
                ..
            }
        );
        let is_supported_return_tail = matches!(tail.kind, ExprKind::Return(..));
        let is_supported_loop_tail = matches!(
            tail.kind,
            ExprKind::Loop {
                source: LoopSource::Loop,
                ..
            }
        );
        // A nested `{ ...; e }` block tail checks its own statements and
        // tail against the same expected type — bindings stay scoped to
        // the inner block. Statement admission is enforced by check_stmt
        // itself, so the flag only excludes non-safe inner blocks.
        let is_supported_block_tail = matches!(
            tail.kind,
            ExprKind::Block(inner) if inner.safety == Safety::Safe
        );
        let is_supported_path_tail = matches!(tail.kind, ExprKind::Path(_));
        // Projection/index tails read composite locals — the scalar
        // result unifies with the expectation like a path tail.
        let is_supported_projection_tail =
            matches!(tail.kind, ExprKind::TupleField { .. } | ExprKind::Index(..));
        if block.stmts.is_empty()
            && !is_supported_projection_tail
            && !is_supported_field_tail
            && !is_supported_call_tail
            && !is_supported_unary_tail
            && !is_supported_binary_tail
            && !is_supported_literal_tail
            && !is_supported_if_tail
            && !is_supported_match_tail
            && !is_supported_return_tail
            && !is_supported_loop_tail
            && !is_supported_block_tail
            && !is_supported_path_tail
        {
            return Err(());
        }
        for stmt in block.stmts {
            if self.check_stmt(stmt).is_err() {
                return Err(());
            }
        }

        self.validate_projection_bases_in(tail)?;
        if self.check_expr_expected(tail, expected).is_err() {
            return Err(());
        }
        self.default_unresolved_literals(literal_floor);
        Ok(())
    }

    fn check_stmt(&mut self, stmt: &Stmt<'hir>) -> Result<(), ()> {
        self.validate_projection_bases_in_stmt(stmt)?;
        if let StmtKind::Expr(expression) = stmt.kind {
            return self.check_expr_stmt(expression);
        }
        if let StmtKind::Assert { cond, msg, .. } = stmt.kind {
            // `assert` conditions take the same Bool-condition gate as `if`,
            // and the optional message is a `Str` literal per N-C-20.
            self.check_if_condition(cond)?;
            if let Some(msg) = msg {
                // The message is a `Str` literal or a `Str`-typed local per
                // N-C-20 — a `Str` parameter or local path qualifies.
                let str_message = matches!(msg.kind, ExprKind::Lit(Lit::Str(_)))
                    || matches!(self.check_operand_local_type(msg), Ok(LocalType::Str));
                if !str_message {
                    return Err(());
                }
            }
            return Ok(());
        }
        if let StmtKind::Assign { lhs, rhs } = stmt.kind {
            return self.check_assign_stmt(lhs, rhs);
        }
        if let StmtKind::AssignOp { op, lhs, rhs } = stmt.kind {
            return self.check_assign_op_stmt(stmt.hir_id, op, lhs, rhs);
        }
        if let StmtKind::Let {
            pat,
            ty,
            init,
            els: Some(else_block),
        } = stmt.kind
        {
            return self.check_let_else(pat, ty, init, else_block);
        }
        let StmtKind::Let {
            pat,
            ty,
            init,
            els: None,
        } = stmt.kind
        else {
            return Err(());
        };

        if let PatKind::Tuple(patterns) = pat.kind {
            return self.check_tuple_let(pat, patterns, ty, init);
        }
        if let PatKind::Slice {
            before,
            rest,
            after,
        } = pat.kind
        {
            return self.check_slice_let(pat, before, &rest, after, ty, init);
        }
        if let PatKind::Ctor { args, .. } = pat.kind {
            return self.check_record_let(pat, args, ty, init);
        }
        if let PatKind::Wild = pat.kind {
            // `let _ = init` (spec 6.12.1): the initializer checks in
            // inference position and nothing binds — the wildcard
            // neither moves nor names the value. An annotated
            // wildcard (`let _: T = ..`) gates with the annotated
            // slice; the annotation positions are binding-oriented.
            if ty.is_some() {
                return Err(());
            }
            self.check_initializer_value(init, None)?;
            return Ok(());
        }
        let PatKind::Binding {
            mode: mode @ (BindingMode::Value | BindingMode::Var),
            binding,
            sub: None,
            ..
        } = pat.kind
        else {
            return Err(());
        };
        self.binding_nodes.insert(binding, pat.hir_id);
        if mode == BindingMode::Var {
            self.mutable_bindings.insert(binding);
        }

        // A composite annotation (`let t: (I32, I64) = ..`) checks the
        // initializer against the interned shape leaf-wise and binds the
        // local to the composite type directly — the scalar inference
        // bookkeeping below is primitive-oriented and does not apply.
        if let Some(ty) = ty {
            if let Some(def) = self
                .input
                .nominal_annotations
                .and_then(|annotations| annotations.get(&ty.hir_id))
            {
                // `let n: N = init` — the initializer checks against the
                // record type through the same nominal shapes record
                // returns use; shapes outside them gate.
                self.check_nominal_tail_expr(init, *def)?;
                self.record_expression_type(init.hir_id, LocalType::Nominal(*def));
                let local_type = LocalType::Nominal(*def);
                self.binding_type_candidates.insert(binding, local_type);
                self.binding_candidate_order.push(binding);
                self.annotated_bindings.insert(binding);
                self.trusted_bindings.insert(binding);
                self.binding_initializer_roots.insert(binding, init.hir_id);
                self.known_bindings.insert(binding, local_type);
                return Ok(());
            }
            if let Some(shape) = self
                .input
                .composite_annotations
                .and_then(|annotations| annotations.get(&ty.hir_id))
            {
                if !matches!(shape, CompositeBindingShape::Primitive(_)) {
                    let local_type = intern_composite_shape(shape, &mut self.composite_types);
                    self.check_composite_expr_expected(init, local_type)?;
                    self.record_expression_type(init.hir_id, local_type);
                    self.binding_type_candidates.insert(binding, local_type);
                    self.binding_candidate_order.push(binding);
                    self.annotated_bindings.insert(binding);
                    self.trusted_bindings.insert(binding);
                    self.binding_initializer_roots.insert(binding, init.hir_id);
                    self.known_bindings.insert(binding, local_type);
                    return Ok(());
                }
            }
        }
        let (annotation, str_annotation) = match ty {
            Some(ty) => match self.input.primitive_types.get(&ty.hir_id).copied() {
                Some(primitive) => {
                    if !supports_primitive_literal(primitive) {
                        return Err(());
                    }
                    (Some(primitive), false)
                }
                None if self
                    .input
                    .str_annotations
                    .is_some_and(|annotations| annotations.contains(&ty.hir_id)) =>
                {
                    (None, true)
                }
                None => return Err(()),
            },
            None => (None, false),
        };
        if let Some(annotation_type) = annotation {
            self.binding_annotation_types
                .insert(binding, annotation_type);
        }

        let errors_before_initializer = self.errors.len();
        let InitializerCheck {
            local_type,
            deferred_neg_result: initializer_is_deferred_neg_result,
            deferred_bitnot_result: initializer_is_deferred_bitnot_result,
        } = if str_annotation {
            InitializerCheck {
                local_type: self.check_str_annotated_initializer(init)?,
                deferred_neg_result: false,
                deferred_bitnot_result: false,
            }
        } else {
            self.check_initializer_value(init, annotation)?
        };

        if initializer_is_deferred_neg_result {
            self.deferred_neg_result_bindings.insert(binding);
        }
        if initializer_is_deferred_bitnot_result {
            self.deferred_bitnot_result_bindings.insert(binding);
        }

        let provenance = initializer_provenance(init);

        if annotation.is_none()
            && matches!(
                provenance.kind,
                ExprKind::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div, _, _)
            )
        {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    matches!(
                        variable.kind,
                        PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                    ) && variable.resolved.is_some()
                        && variable.additional_site.is_none()
                }) {
                    self.resolved_computed_literal_paths.insert(binding);
                }
            }
        }

        let has_direct_integer_bitwise_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(literal)
                    if primitive_literal_kind(literal)
                        == Some(PrimitiveLiteralKind::Integer)
            ) && matches!(
                right.kind,
                ExprKind::Lit(literal)
                    if primitive_literal_kind(literal)
                        == Some(PrimitiveLiteralKind::Integer)
            )
        );
        if annotation.is_none() && has_direct_integer_bitwise_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_bitwise_pair_paths.insert(binding);
                }
            }
        }

        let has_direct_integer_addition_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::Add,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(Lit::Int { .. })
            ) && matches!(
                right.kind,
                ExprKind::Lit(Lit::Int { .. })
            )
        );
        if annotation.is_none() && has_direct_integer_addition_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_addition_pair_paths.insert(binding);
                }
            }
        }

        let has_direct_integer_subtraction_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::Sub,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(Lit::Int { .. })
            ) && matches!(
                right.kind,
                ExprKind::Lit(Lit::Int { .. })
            )
        );
        if annotation.is_none() && has_direct_integer_subtraction_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_subtraction_pair_paths
                        .insert(binding);
                }
            }
        }

        let has_direct_integer_multiplication_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::Mul,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(Lit::Int { .. })
            ) && matches!(
                right.kind,
                ExprKind::Lit(Lit::Int { .. })
            )
        );
        if annotation.is_none() && has_direct_integer_multiplication_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_multiplication_pair_paths
                        .insert(binding);
                }
            }
        }

        let has_direct_integer_division_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::Div,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(Lit::Int { .. })
            ) && matches!(
                right.kind,
                ExprKind::Lit(Lit::Int { .. })
            )
        );
        if annotation.is_none() && has_direct_integer_division_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_division_pair_paths.insert(binding);
                }
            }
        }

        let has_direct_integer_remainder_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::Rem,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(Lit::Int { .. })
            ) && matches!(
                right.kind,
                ExprKind::Lit(Lit::Int { .. })
            )
        );
        if annotation.is_none() && has_direct_integer_remainder_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_remainder_pair_paths
                        .insert(binding);
                }
            }
        }

        let has_direct_integer_wrapping_literal_pair = matches!(
            provenance.kind,
            ExprKind::Binary(
                BinOp::WrapAdd | BinOp::WrapSub | BinOp::WrapMul,
                left,
                right
            ) if matches!(
                left.kind,
                ExprKind::Lit(Lit::Int { .. })
            ) && matches!(
                right.kind,
                ExprKind::Lit(Lit::Int { .. })
            )
        );
        if annotation.is_none() && has_direct_integer_wrapping_literal_pair {
            if let LocalType::LiteralVariable(id) = local_type {
                if self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer
                        && variable.resolved.is_none()
                        && variable.additional_site.is_some()
                }) {
                    self.unannotated_integer_wrapping_pair_paths.insert(binding);
                }
            }
        }

        if annotation.is_none() {
            if let ExprKind::Lit(literal) = provenance.kind {
                match primitive_literal_kind(literal) {
                    Some(PrimitiveLiteralKind::Integer) => {
                        self.direct_unannotated_integer_literals.insert(binding);
                    }
                    Some(PrimitiveLiteralKind::FloatingPoint) => {
                        self.direct_unannotated_float_literals.insert(binding);
                    }
                    Some(
                        PrimitiveLiteralKind::Bool
                        | PrimitiveLiteralKind::Byte
                        | PrimitiveLiteralKind::Character,
                    )
                    | None => {}
                }
            }
        }
        self.record_expression_type(init.hir_id, local_type);
        if let Some(local_type) = annotation
            .map(LocalType::Concrete)
            .or(str_annotation.then_some(LocalType::Str))
        {
            self.binding_type_candidates.insert(binding, local_type);
            self.binding_candidate_order.push(binding);
            self.annotated_bindings.insert(binding);
            self.binding_initializer_roots.insert(binding, init.hir_id);
            self.trusted_bindings.insert(binding);
        } else if self.errors.len() == errors_before_initializer
            && !matches!(
                local_type,
                LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
            )
        {
            self.binding_type_candidates.insert(binding, local_type);
            self.binding_candidate_order.push(binding);
            self.binding_initializer_roots.insert(binding, init.hir_id);
            self.trusted_bindings.insert(binding);
        }
        if let Some(source_binding) = self.plain_local_path_binding(provenance) {
            if self.deferred_neg_result_bindings.contains(&source_binding) {
                self.deferred_neg_result_bindings.insert(binding);
            }
            if self
                .deferred_bitnot_result_bindings
                .contains(&source_binding)
            {
                self.deferred_bitnot_result_bindings.insert(binding);
            }

            let source_has_resolved_computed_literal_provenance = self
                .resolved_computed_literal_paths
                .contains(&source_binding);
            if can_track_resolved_computed_literal_alias(
                source_has_resolved_computed_literal_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.resolved_computed_literal_paths.insert(binding);
            }

            let source_has_integer_bitwise_pair_provenance = self
                .unannotated_integer_bitwise_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_bitwise_pair_alias(
                source_has_integer_bitwise_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_bitwise_pair_paths.insert(binding);
            }

            let source_has_integer_addition_pair_provenance = self
                .unannotated_integer_addition_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_addition_pair_alias(
                source_has_integer_addition_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_addition_pair_paths.insert(binding);
            }

            let source_has_integer_subtraction_pair_provenance = self
                .unannotated_integer_subtraction_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_subtraction_pair_alias(
                source_has_integer_subtraction_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_subtraction_pair_paths
                    .insert(binding);
            }

            let source_has_integer_multiplication_pair_provenance = self
                .unannotated_integer_multiplication_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_multiplication_pair_alias(
                source_has_integer_multiplication_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_multiplication_pair_paths
                    .insert(binding);
            }

            let source_has_integer_division_pair_provenance = self
                .unannotated_integer_division_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_division_pair_alias(
                source_has_integer_division_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_division_pair_paths.insert(binding);
            }

            let source_has_integer_remainder_pair_provenance = self
                .unannotated_integer_remainder_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_remainder_pair_alias(
                source_has_integer_remainder_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_remainder_pair_paths
                    .insert(binding);
            }

            let source_has_integer_wrapping_pair_provenance = self
                .unannotated_integer_wrapping_pair_paths
                .contains(&source_binding);
            if can_track_unannotated_integer_wrapping_pair_alias(
                source_has_integer_wrapping_pair_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_wrapping_pair_paths.insert(binding);
            }

            let source_has_integer_literal_provenance = self
                .direct_unannotated_integer_literals
                .contains(&source_binding)
                || self
                    .unannotated_integer_literal_aliases
                    .contains(&source_binding);
            if can_track_unannotated_integer_literal_alias(
                source_has_integer_literal_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_integer_literal_aliases.insert(binding);
            }
            let source_has_float_literal_provenance = self
                .direct_unannotated_float_literals
                .contains(&source_binding)
                || self
                    .unannotated_float_literal_aliases
                    .contains(&source_binding);
            if can_track_unannotated_float_literal_alias(
                source_has_float_literal_provenance,
                matches!(provenance.kind, ExprKind::Path(_)),
                annotation.is_some(),
            ) {
                self.unannotated_float_literal_aliases.insert(binding);
            }
        }
        self.known_bindings.insert(binding, local_type);
        Ok(())
    }

    /// Tuple destructuring in `let` (spec 6.21.2): the initializer must
    /// synthesize a tuple composite whose arity matches the pattern, and
    /// each element type binds to its subpattern — the binding shares the
    /// element's inference state, so `let (a, b) = (x, 1)` keeps the
    /// literal `1` a variable until later constraints resolve it.
    /// Annotated destructuring, refutable subpatterns and slice patterns
    /// stay gated for their own slices.
    /// Record destructuring in plain `let` — `let P(x: a) = p` (spec
    /// 6.21.3): the scan keys the pattern's constructor site with the
    /// field types, the initializer must type as the same record
    /// through the shapes let-else scrutinees use, and each argument's
    /// binding installs at its field's type. Record constructors are
    /// irrefutable, so no divergence or coverage reasoning applies.
    /// Cross-type initializers and non-path/call shapes gate with the
    /// bounded slice, mirroring the let-else scrutinee admission.
    fn check_record_let(
        &mut self,
        pat: &'hir Pat<'hir>,
        args: Option<&'hir [sai_hir::patterns::PatArg<'hir>]>,
        ty: Option<&'hir sai_hir::types::Ty<'hir>>,
        init: &'hir Expr<'hir>,
    ) -> Result<(), ()> {
        let Some(site) = self
            .input
            .enum_pattern_sites
            .and_then(|sites| sites.get(&pat.hir_id))
            .cloned()
        else {
            return Err(());
        };
        // Enum constructors in plain `let`: single-variant enums are
        // irrefutable and destructure like records do, while
        // multi-variant constructors are refutable — `let` requires
        // irrefutable patterns (spec 6.12.1), so they diagnose
        // `REFUTABLE_PATTERN_IN_LET` and the payload bindings install
        // as errors for recovery.
        if site.variant != usize::MAX {
            let variant_count = self
                .input
                .enum_variant_counts
                .and_then(|counts| counts.get(&site.def))
                .copied();
            match variant_count {
                Some(1) => {}
                Some(_) => {
                    self.errors.push(PrimitiveBodyError {
                        node: pat.hir_id,
                        kind: PrimitiveBodyErrorKind::RefutablePatternInLet,
                    });
                    if let Some(args) = args {
                        for arg in args {
                            if let PatKind::Binding {
                                mode: BindingMode::Value,
                                binding,
                                sub: None,
                                ..
                            } = arg.pat.kind
                            {
                                self.binding_nodes.insert(binding, arg.pat.hir_id);
                                self.known_bindings.insert(binding, LocalType::Error(None));
                            }
                        }
                    }
                    return Ok(());
                }
                None => return Err(()),
            }
        }
        // An annotation must name the same record — the nominal
        // annotation machinery annotated bindings already use.
        if let Some(ty) = ty {
            let annotated = self
                .input
                .nominal_annotations
                .and_then(|annotations| annotations.get(&ty.hir_id))
                .copied();
            if annotated != Some(site.def) {
                return Err(());
            }
        }
        let init_type = match init.kind {
            ExprKind::Path(_) => self.check_local_path(init)?,
            ExprKind::Call { .. } => self.check_direct_call(init)?,
            _ => return Err(()),
        };
        if init_type != LocalType::Nominal(site.def) {
            return Err(());
        }
        self.record_expression_type(init.hir_id, init_type);
        // Payload bindings install permanently — the record pattern is
        // irrefutable, so every binding is visible after the statement.
        if let Some(args) = args {
            for (index, arg) in args.iter().enumerate() {
                let Some(payload_type) = Self::pattern_payload_leaf(&site, index, arg) else {
                    // Unknown fields were diagnosed scan-side — install
                    // the binding as error so the body checks cleanly.
                    if let PatKind::Binding {
                        mode: BindingMode::Value,
                        binding,
                        sub: None,
                        ..
                    } = arg.pat.kind
                    {
                        self.binding_nodes.insert(binding, arg.pat.hir_id);
                        self.known_bindings.insert(binding, LocalType::Error(None));
                    }
                    continue;
                };
                let PatKind::Binding {
                    mode: BindingMode::Value,
                    binding,
                    sub: None,
                    ..
                } = arg.pat.kind
                else {
                    return Err(());
                };
                let local_type = match payload_type {
                    ConstructorFieldType::Primitive(primitive) => LocalType::Concrete(primitive),
                    ConstructorFieldType::Str => LocalType::Str,
                    ConstructorFieldType::Record(def) => LocalType::Nominal(def),
                    ConstructorFieldType::Array { .. }
                    | ConstructorFieldType::Tuple(_)
                    | ConstructorFieldType::Unit => {
                        return Err(());
                    }
                };
                self.binding_nodes.insert(binding, arg.pat.hir_id);
                self.known_bindings.insert(binding, local_type);
            }
        }
        Ok(())
    }

    fn check_tuple_let(
        &mut self,
        pat: &Pat<'hir>,
        patterns: &'hir [Pat<'hir>],
        ty: Option<&'hir Ty<'hir>>,
        init: &'hir Expr<'hir>,
    ) -> Result<(), ()> {
        if let Some(ty) = ty {
            // An annotated tuple destructuring — `let (a, b): (I32, I64)
            // = init` — checks the initializer against the interned
            // shape leaf-wise like an annotated composite binding, then
            // binds the pattern elements from the shape types (spec
            // 6.21.2: the pattern matches at the type, so its arity is
            // the shape's). Non-composite and array annotations gate —
            // tuple patterns only destructure tuple types.
            let Some(shape) = self
                .input
                .composite_annotations
                .and_then(|annotations| annotations.get(&ty.hir_id))
            else {
                return Err(());
            };
            if !matches!(shape, CompositeBindingShape::Tuple(_)) {
                // A tuple pattern annotated with an array type can
                // never match — the wrong-kind annotation is a certain
                // `TYPE_MISMATCH` naming both sides. The initializer
                // still checks in inference position so its own errors
                // surface; the bindings recover as error types.
                self.errors.push(PrimitiveBodyError {
                    node: pat.hir_id,
                    kind: PrimitiveBodyErrorKind::PatternTypeMismatch {
                        pattern_tuple: true,
                        found: CompositeMismatchOperand::Composite(shape.clone()),
                    },
                });
                let _ = self.check_initializer_value(init, None);
                self.bind_error_pattern_elements(patterns);
                return Ok(());
            }
            let local_type = intern_composite_shape(shape, &mut self.composite_types);
            self.check_composite_expr_expected(init, local_type)?;
            self.record_expression_type(init.hir_id, local_type);
            let LocalType::Composite(composite) = local_type else {
                return Err(());
            };
            let Some(CompositeType::Tuple(element_types)) =
                self.composite_types.get(composite).cloned()
            else {
                return Err(());
            };
            if element_types.len() != patterns.len() {
                self.errors.push(PrimitiveBodyError {
                    node: pat.hir_id,
                    kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                        expected: element_types.len(),
                        found: patterns.len(),
                    },
                });
                self.bind_tuple_pattern(patterns, &element_types)?;
                if patterns.len() > element_types.len() {
                    self.bind_error_pattern_elements(&patterns[element_types.len()..]);
                }
                return Ok(());
            }
            return self.bind_tuple_pattern(patterns, &element_types);
        }
        let local_type = self.check_initializer_value(init, None)?.local_type;
        let tuple_elements = match local_type {
            LocalType::Composite(composite) => match self.composite_types.get(composite).cloned() {
                Some(CompositeType::Tuple(element_types)) => Some(element_types),
                _ => None,
            },
            _ => None,
        };
        let Some(element_types) = tuple_elements else {
            // A tuple pattern only destructures tuple types — anything
            // else is a certain `TYPE_MISMATCH` (spec: a tuple pattern
            // against a non-tuple type). Error-typed initializers
            // already reported their own error, so they bind error
            // elements for recovery without a cascade diagnostic.
            if matches!(local_type, LocalType::Error(_)) {
                self.bind_error_pattern_elements(patterns);
                return Ok(());
            }
            let Some(operand) = self.pattern_mismatch_operand(local_type) else {
                return Err(());
            };
            self.errors.push(PrimitiveBodyError {
                node: pat.hir_id,
                kind: PrimitiveBodyErrorKind::PatternTypeMismatch {
                    pattern_tuple: true,
                    found: operand,
                },
            });
            self.bind_error_pattern_elements(patterns);
            return Ok(());
        };
        if element_types.len() != patterns.len() {
            self.errors.push(PrimitiveBodyError {
                node: pat.hir_id,
                kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                    expected: element_types.len(),
                    found: patterns.len(),
                },
            });
            // Recover like the checker: bind the shared prefix so uses of
            // the healthy elements still type-check, and give the missing
            // elements error types so their uses do not cascade.
            self.bind_tuple_pattern(patterns, &element_types)?;
            if patterns.len() > element_types.len() {
                self.bind_error_pattern_elements(&patterns[element_types.len()..]);
            }
            return Ok(());
        }
        self.bind_tuple_pattern(patterns, &element_types)
    }

    /// Array destructuring in `let` position — `let [a, b] = arr`
    /// (spec 6.21.2): the initializer must synthesize an array, the
    /// pattern arity checks against its length, and prefix/suffix
    /// elements bind the element type. A rest marker without a name
    /// (`[first, ..]`) absorbs the middle; a named rest and slice
    /// patterns in `match` position stay gated with the exhaustiveness
    /// machinery they need.
    fn check_slice_let(
        &mut self,
        pat: &Pat<'hir>,
        before: &'hir [Pat<'hir>],
        rest: &Option<Option<&'hir Pat<'hir>>>,
        after: &'hir [Pat<'hir>],
        ty: Option<&'hir Ty<'hir>>,
        init: &'hir Expr<'hir>,
    ) -> Result<(), ()> {
        // Named rest bindings (`[first, rest @ ..]`) bind a sub-array
        // whose length arithmetic the composite arena cannot express
        // yet.
        if matches!(rest, Some(Some(_))) {
            return Err(());
        }
        let (elem, len) = if let Some(ty) = ty {
            // An annotated slice destructuring — `let [a, b]:
            // Array<I32, 2> = init` — checks the initializer against
            // the interned array shape leaf-wise like the annotated
            // composite bindings do, then binds the pattern elements
            // from the shape's element type. Non-array annotations
            // gate — slice patterns only destructure arrays.
            let Some(shape) = self
                .input
                .composite_annotations
                .and_then(|annotations| annotations.get(&ty.hir_id))
            else {
                return Err(());
            };
            if !matches!(shape, CompositeBindingShape::Array { .. }) {
                // A slice pattern annotated with a tuple type can
                // never match — the wrong-kind annotation is a certain
                // `TYPE_MISMATCH` like the tuple pattern's mirror.
                self.errors.push(PrimitiveBodyError {
                    node: pat.hir_id,
                    kind: PrimitiveBodyErrorKind::PatternTypeMismatch {
                        pattern_tuple: false,
                        found: CompositeMismatchOperand::Composite(shape.clone()),
                    },
                });
                let _ = self.check_initializer_value(init, None);
                self.bind_error_pattern_elements(before);
                self.bind_error_pattern_elements(after);
                return Ok(());
            }
            let local_type = intern_composite_shape(shape, &mut self.composite_types);
            self.check_composite_expr_expected(init, local_type)?;
            self.record_expression_type(init.hir_id, local_type);
            let LocalType::Composite(composite) = local_type else {
                return Err(());
            };
            let Some(CompositeType::Array { elem, len }) =
                self.composite_types.get(composite).cloned()
            else {
                return Err(());
            };
            (elem, len)
        } else {
            let local_type = self.check_initializer_value(init, None)?.local_type;
            let array_shape = match local_type {
                LocalType::Composite(composite) => {
                    match self.composite_types.get(composite).cloned() {
                        Some(CompositeType::Array { elem, len }) => Some((elem, len)),
                        _ => None,
                    }
                }
                _ => None,
            };
            let Some((elem, len)) = array_shape else {
                // A slice pattern only tests arrays — anything else,
                // including tuples, is a certain `TYPE_MISMATCH` (spec
                // N-C-36: even `Vec<U>` mismatches). Error-typed
                // initializers bind error elements without cascading.
                if matches!(local_type, LocalType::Error(_)) {
                    self.bind_error_pattern_elements(before);
                    self.bind_error_pattern_elements(after);
                    return Ok(());
                }
                let Some(operand) = self.pattern_mismatch_operand(local_type) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node: pat.hir_id,
                    kind: PrimitiveBodyErrorKind::PatternTypeMismatch {
                        pattern_tuple: false,
                        found: operand,
                    },
                });
                self.bind_error_pattern_elements(before);
                self.bind_error_pattern_elements(after);
                return Ok(());
            };
            (elem, len)
        };
        // Without a rest marker the pattern is exact: anything else is
        // an arity mismatch. With one, the prefix and suffix must fit
        // inside the array — too many elements can never match.
        let exact = before.len() + after.len();
        let mismatched = if rest.is_some() {
            exact > len
        } else {
            exact != len
        };
        if mismatched {
            self.errors.push(PrimitiveBodyError {
                node: pat.hir_id,
                kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                    expected: len,
                    found: exact,
                },
            });
        }
        // Bind the prefix and suffix elements to the array's element
        // type — every position carries the same type, so recovery is
        // simply to bind them all even when the arity mismatched.
        let element_types: Vec<LocalType> = std::iter::repeat_n(elem, before.len())
            .chain(std::iter::repeat_n(elem, after.len()))
            .collect();
        let ordered: Vec<&Pat<'hir>> = before.iter().chain(after.iter()).collect();
        for (pattern, element_type) in ordered.iter().zip(element_types.iter().copied()) {
            self.bind_tuple_pattern(std::slice::from_ref(*pattern), &[element_type])?;
        }
        Ok(())
    }

    fn bind_error_pattern_elements(&mut self, patterns: &'hir [Pat<'hir>]) {
        for pattern in patterns {
            match pattern.kind {
                PatKind::Wild => {}
                PatKind::Binding {
                    mode: mode @ (BindingMode::Value | BindingMode::Var),
                    binding,
                    sub: None,
                    ..
                } => {
                    self.binding_nodes.insert(binding, pattern.hir_id);
                    if mode == BindingMode::Var {
                        self.mutable_bindings.insert(binding);
                    }
                    self.known_bindings.insert(binding, LocalType::Error(None));
                }
                PatKind::Tuple(nested) => self.bind_error_pattern_elements(nested),
                _ => {}
            }
        }
    }

    fn bind_tuple_pattern(
        &mut self,
        patterns: &'hir [Pat<'hir>],
        element_types: &[LocalType],
    ) -> Result<(), ()> {
        for (pattern, element_type) in patterns.iter().zip(element_types.iter().copied()) {
            match pattern.kind {
                // A literal leaf — `(0, b)` — checks against the
                // element type exactly like a top-level literal arm
                // checks against the scrutinee: the leaf never binds,
                // and a mismatch diagnoses at the leaf rather than
                // gating the arm.
                PatKind::Lit(literal) => {
                    let LocalType::Concrete(primitive) = element_type else {
                        return Err(());
                    };
                    self.check_match_literal_pattern(literal, pattern.hir_id, primitive)?;
                }
                // A unit constructor leaf — `(Color.Red, x)` — narrows
                // the arm to one variant of the element's enum: the
                // scan-resolved site must name a payload-less variant
                // of exactly that nominal type. The leaf binds nothing
                // and never makes the arm irrefutable, mirroring the
                // literal leaf rule.
                // A payload constructor leaf — `(Some(sensor_value),
                // Some(sensor_minute))` — narrows the arm to one variant
                // and binds the payload positions leaf-wise exactly like
                // a top-level payload constructor arm does: the site
                // keys the variant against the element's nominal
                // identity, and each positional binding installs at the
                // variant's payload type.
                PatKind::Ctor {
                    args: Some(ctor_args),
                    has_rest,
                    ..
                } => {
                    let LocalType::Nominal(enum_def) = element_type else {
                        return Err(());
                    };
                    let Some(site) = self
                        .input
                        .enum_pattern_sites
                        .and_then(|sites| sites.get(&pattern.hir_id))
                    else {
                        return Err(());
                    };
                    if site.def != enum_def || site.variant == usize::MAX {
                        return Err(());
                    }
                    // Arity is part of the pattern's type correctness
                    // exactly like at a top-level constructor arm: a
                    // missing payload never becomes an implicit wildcard
                    // without `..`, and `E.V()` on a unit variant is an
                    // arity error of its own. Record-shaped patterns key
                    // fields by name, so their missing/unknown-field
                    // validation stays with the scan.
                    let payload_len = site.payload.len();
                    let arg_count = ctor_args.len();
                    let arity_wrong = site.record.is_none()
                        && if has_rest {
                            arg_count > payload_len
                        } else {
                            arg_count != payload_len
                        };
                    let unit_with_parens = site.record.is_none() && payload_len == 0 && !has_rest;
                    if arity_wrong || unit_with_parens {
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                expected: payload_len,
                                found: arg_count,
                            },
                        });
                    }
                    for (index, arg) in ctor_args.iter().enumerate() {
                        if matches!(arg.pat.kind, PatKind::Wild) {
                            continue;
                        }
                        let Some(payload_type) = Self::pattern_payload_leaf(site, index, arg)
                        else {
                            // Out-of-range tuple positions already
                            // produced the arity diagnostic, and unknown
                            // record fields were diagnosed by the scan —
                            // skip them for recovery exactly like the
                            // top-level constructor-arm walk does.
                            continue;
                        };
                        let PatKind::Binding {
                            mode: mode @ (BindingMode::Value | BindingMode::Var),
                            binding,
                            sub: None,
                            ..
                        } = arg.pat.kind
                        else {
                            return Err(());
                        };
                        let local_type = match payload_type {
                            ConstructorFieldType::Primitive(primitive) => {
                                LocalType::Concrete(primitive)
                            }
                            ConstructorFieldType::Str => LocalType::Str,
                            ConstructorFieldType::Record(def) => LocalType::Nominal(def),
                            ConstructorFieldType::Array { .. }
                            | ConstructorFieldType::Tuple(_)
                            | ConstructorFieldType::Unit => {
                                return Err(());
                            }
                        };
                        self.binding_nodes.insert(binding, arg.pat.hir_id);
                        if mode == BindingMode::Var {
                            self.mutable_bindings.insert(binding);
                        }
                        self.known_bindings.insert(binding, local_type);
                    }
                }
                PatKind::Ctor { args: None, .. } => {
                    let LocalType::Nominal(enum_def) = element_type else {
                        return Err(());
                    };
                    let Some(site) = self
                        .input
                        .enum_pattern_sites
                        .and_then(|sites| sites.get(&pattern.hir_id))
                    else {
                        return Err(());
                    };
                    if site.def != enum_def || site.variant == usize::MAX {
                        return Err(());
                    }
                    // A bare tuple-variant constructor is not an implicit
                    // wildcard either: without parentheses the payload is
                    // missing, which is `PATTERN_ARITY_MISMATCH` exactly
                    // like at a top-level constructor arm (spec 6.21.3).
                    if site.record.is_none() && !site.payload.is_empty() {
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                expected: site.payload.len(),
                                found: 0,
                            },
                        });
                        continue;
                    }
                    if site.record.is_some() {
                        return Err(());
                    }
                }
                PatKind::Wild => {}
                PatKind::Binding {
                    mode: mode @ (BindingMode::Value | BindingMode::Var),
                    binding,
                    sub: None,
                    ..
                } => {
                    self.binding_nodes.insert(binding, pattern.hir_id);
                    if mode == BindingMode::Var {
                        self.mutable_bindings.insert(binding);
                    }
                    self.known_bindings.insert(binding, element_type);
                    // A destructured literal element is the same
                    // unannotated literal binding a direct `let n = 1`
                    // introduces — unary and operator provenance treat it
                    // alike, or `-n` on the element would gate.
                    if let LocalType::LiteralVariable(id) = element_type {
                        if let Some(variable) = self.literal_variables.get(id) {
                            match variable.kind {
                                PrimitiveLiteralKind::Integer => {
                                    self.direct_unannotated_integer_literals.insert(binding);
                                }
                                PrimitiveLiteralKind::FloatingPoint => {
                                    self.direct_unannotated_float_literals.insert(binding);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                // Nested tuple patterns destructure nested composites the
                // same way; a scalar element here means the pattern is not
                // a tuple for its type, which stays gated in this slice.
                PatKind::Tuple(nested) => {
                    // Error-typed elements already carry their own
                    // diagnostic upstream — recover the nested bindings as
                    // error types so uses do not cascade past it.
                    if matches!(
                        element_type,
                        LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
                    ) {
                        self.bind_error_pattern_elements(nested);
                        continue;
                    }
                    let LocalType::Composite(composite) = element_type else {
                        // A tuple pattern against a scalar or inference
                        // element is a type mismatch (spec 6.21.2) — the
                        // bindings recover as error types.
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::TuplePatternOnNonTuple,
                        });
                        self.bind_error_pattern_elements(nested);
                        continue;
                    };
                    let Some(CompositeType::Tuple(nested_types)) =
                        self.composite_types.get(composite).cloned()
                    else {
                        // An array element is not a tuple either.
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::TuplePatternOnNonTuple,
                        });
                        self.bind_error_pattern_elements(nested);
                        continue;
                    };
                    if nested_types.len() != nested.len() {
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                expected: nested_types.len(),
                                found: nested.len(),
                            },
                        });
                        // Recover like the top level: bind the shared
                        // prefix and error-type the missing elements so
                        // uses do not cascade past the diagnostic.
                        self.bind_tuple_pattern(nested, &nested_types)?;
                        if nested.len() > nested_types.len() {
                            self.bind_error_pattern_elements(&nested[nested_types.len()..]);
                        }
                        continue;
                    }
                    self.bind_tuple_pattern(nested, &nested_types)?;
                }
                // Nested slice patterns destructure array elements the
                // same way the top-level slice checker does: the
                // element must be an array, the arity checks against
                // its length, and prefix/suffix elements bind the
                // element type. A bare rest marker absorbs the middle;
                // named rests stay gated with the length arithmetic.
                PatKind::Slice {
                    before,
                    rest,
                    after,
                } => {
                    if matches!(rest, Some(Some(_))) {
                        return Err(());
                    }
                    if matches!(
                        element_type,
                        LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
                    ) {
                        for nested in before.iter().chain(after.iter()) {
                            self.bind_error_pattern_elements(std::slice::from_ref(nested));
                        }
                        continue;
                    }
                    let array_element = match element_type {
                        LocalType::Composite(composite) => {
                            match self.composite_types.get(composite).cloned() {
                                Some(CompositeType::Array { elem, len }) => Some((elem, len)),
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    let Some((elem, len)) = array_element else {
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::SlicePatternOnNonArray,
                        });
                        for nested in before.iter().chain(after.iter()) {
                            self.bind_error_pattern_elements(std::slice::from_ref(nested));
                        }
                        continue;
                    };
                    let exact = before.len() + after.len();
                    let mismatched = if rest.is_some() {
                        exact > len
                    } else {
                        exact != len
                    };
                    if mismatched {
                        self.errors.push(PrimitiveBodyError {
                            node: pattern.hir_id,
                            kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                expected: len,
                                found: exact,
                            },
                        });
                    }
                    for nested in before.iter().chain(after.iter()) {
                        self.bind_tuple_pattern(std::slice::from_ref(nested), &[elem])?;
                    }
                }
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn check_arithmetic(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        if operator == BinOp::Rem {
            return self.check_remainder(left, right, expression);
        }
        if matches!(operator, BinOp::WrapAdd | BinOp::WrapSub | BinOp::WrapMul) {
            return self.check_wrapping(operator, left, right, expression);
        }

        if let ExprKind::Lit(literal) = left.kind {
            let Some(kind) = primitive_literal_kind(literal) else {
                return Err(());
            };
            if matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div)
                && matches!(
                    kind,
                    PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                )
            {
                if let Some(LocalType::LiteralVariable(id)) =
                    self.check_operand_local_type(right).ok()
                {
                    let Some(variable) = self.literal_variables.get(id) else {
                        return Err(());
                    };
                    if variable.resolved.is_none() {
                        match (kind, variable.kind) {
                            (PrimitiveLiteralKind::Integer, PrimitiveLiteralKind::Integer) => {
                                self.add_integer_literal_constraint(id, literal, left.hir_id)?;
                            }
                            (
                                PrimitiveLiteralKind::FloatingPoint,
                                PrimitiveLiteralKind::FloatingPoint,
                            ) => {
                                self.add_float_literal_constraint(id, literal, left.hir_id)?;
                            }
                            _ => return Err(()),
                        }
                        return Ok(LocalType::LiteralVariable(id));
                    }
                }
            }
            if matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div)
                && kind == PrimitiveLiteralKind::Integer
                && matches!(right.kind, ExprKind::Lit(Lit::Int { .. }))
            {
                let local_type =
                    self.local_type_for_unannotated_literal(literal, kind, left.hir_id);
                let LocalType::LiteralVariable(id) = local_type else {
                    return Err(());
                };
                let ExprKind::Lit(right_literal) = right.kind else {
                    return Err(());
                };
                self.add_integer_literal_constraint(id, right_literal, right.hir_id)?;
                return Ok(local_type);
            }
            // An error right operand propagates: diagnostic-backed
            // errors keep their already-reported diagnostic visible, and
            // a `!` operand coerces — the literal's inference variable
            // stays unresolved either way.
            if let Ok(error_type @ LocalType::Error(_)) = self.check_operand_local_type(right) {
                // The left literal still registers its inference
                // variable so a later annotation or tail range-checks
                // it — diverging operands do not erase the literal's
                // own constraints.
                if matches!(
                    kind,
                    PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                ) {
                    self.local_type_for_unannotated_literal(literal, kind, left.hir_id);
                }
                return Ok(error_type);
            }
            let right_type = self
                .check_operand_local_type(right)
                .ok()
                .and_then(|local_type| self.concrete_local_type(local_type))
                .ok_or(())?;

            return match primitive_arithmetic_literal_left_result(operator, kind, right_type) {
                PrimitiveArithmeticResult::Type(expected) => {
                    let local_type =
                        self.local_type_for_unannotated_literal(literal, kind, left.hir_id);
                    let LocalType::LiteralVariable(id) = local_type else {
                        return Err(());
                    };
                    self.resolve_literal_variable(id, expected)?;
                    Ok(local_type)
                }
                PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                    let local_type =
                        self.local_type_for_unannotated_literal(literal, kind, left.hir_id);
                    self.errors.push(PrimitiveBodyError {
                        node: right.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                    });
                    // A failed family constraint leaves the synthesized left
                    // literal variable available to an annotation or tail.
                    Ok(local_type)
                }
                PrimitiveArithmeticResult::Unsupported => Err(()),
            };
        }

        let left_local_type = self.check_operand_local_type(left).ok().ok_or(())?;
        // An error left operand produced *with* a diagnostic (`t.5` out
        // of range) propagates instead of gating, so the error is not
        // hidden behind the implementation gate. A silent error type —
        // an `if` whose branches all `return` carries no diagnostic —
        // must not skip the operator's own validation, so it gates as
        // before. The right operand still checks for recovery.
        if let LocalType::Error(_) = left_local_type {
            // An error left operand is either diagnostic-backed (an
            // out-of-range projection already reported) or the `!` of a
            // diverging `if`/`match`. Either way the arithmetic must not
            // gate: gating would discard diagnostics the body already
            // produced. `!` coerces to the other operand's type, so with
            // a concrete right operand the operator validates as if the
            // left had that type; against a literal or another error the
            // error propagates without further commitment.
            match self.check_operand_local_type(right) {
                Ok(LocalType::Concrete(right_type)) => {
                    // `!` coerces to the right operand's type, so the
                    // operator validates as if both operands had it.
                    // The result stays the error type: committing to
                    // the numeric result would let a later projection
                    // gate the body and swallow the operand's diagnostic.
                    return match primitive_arithmetic_result(operator, right_type, right_type) {
                        PrimitiveArithmeticResult::Type(_) => Ok(left_local_type),
                        _ => {
                            self.report_operator_not_supported(
                                expression,
                                operator,
                                PrimitiveOperatorOperand::Concrete(right_type),
                            );
                            Ok(left_local_type)
                        }
                    };
                }
                Ok(_) => {
                    return Ok(left_local_type);
                }
                Err(()) => {
                    // Literal right operands error out of the operand
                    // checker by design — register the numeric literal's
                    // inference variable so a later annotation or tail
                    // still range-checks it, then propagate the error.
                    if let ExprKind::Lit(literal) = right.kind {
                        if let Some(kind) = primitive_literal_kind(literal) {
                            if matches!(
                                kind,
                                PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                            ) {
                                self.local_type_for_unannotated_literal(
                                    literal,
                                    kind,
                                    right.hir_id,
                                );
                                return Ok(left_local_type);
                            }
                        }
                    }
                    // A genuinely unsupported right operand keeps the
                    // gate — the error operand must not launder it into
                    // acceptance.
                    return Err(());
                }
            }
        }
        let unresolved_literal_variable = matches!(left_local_type, LocalType::LiteralVariable(id)
            if self
                .literal_variables
                .get(id)
                .is_some_and(|variable| variable.resolved.is_none()));
        if unresolved_literal_variable {
            let LocalType::LiteralVariable(id) = left_local_type else {
                return Err(());
            };
            if !matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
                return Err(());
            }
            if !matches!(right.kind, ExprKind::Lit(_)) {
                // `x op path` with a concretely typed right operand resolves
                // the variable to the operand's type when the family admits
                // it and the operator exists for that type pair.
                if let Some(right_type) = self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                {
                    match primitive_arithmetic_result(operator, right_type, right_type) {
                        PrimitiveArithmeticResult::Type(_) => {
                            self.resolve_literal_variable(id, right_type)?;
                            return Ok(left_local_type);
                        }
                        _ => return Err(()),
                    }
                }
                // `x op y` with both sides unresolved literal variables of
                // one kind merges them so they resolve to a single type.
                // The left variable must be numeric: the merge defers the
                // operator check, and `+ - * /` only exist on integer and
                // floating-point primitives.
                if let Some(LocalType::LiteralVariable(other)) =
                    self.check_operand_local_type(right).ok()
                    && self.literal_variables.get(id).is_some_and(|variable| {
                        matches!(
                            variable.kind,
                            PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                        )
                    })
                {
                    let Some(other_variable) = self.literal_variables.get(other) else {
                        return Err(());
                    };
                    if other_variable.resolved.is_none() {
                        self.merge_literal_variables(id, other)?;
                        return Ok(left_local_type);
                    }
                }
                return Err(());
            }
            let ExprKind::Lit(literal) = right.kind else {
                return Err(());
            };
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            match (variable.kind, primitive_literal_kind(literal)) {
                (PrimitiveLiteralKind::Integer, Some(PrimitiveLiteralKind::Integer)) => {
                    self.add_integer_literal_constraint(id, literal, right.hir_id)?;
                }
                (
                    PrimitiveLiteralKind::FloatingPoint,
                    Some(PrimitiveLiteralKind::FloatingPoint),
                ) => {
                    self.add_float_literal_constraint(id, literal, right.hir_id)?;
                }
                _ => return Err(()),
            }
            return Ok(left_local_type);
        }
        let left_type = self.concrete_local_type(left_local_type).ok_or(())?;

        if let ExprKind::Lit(literal) = right.kind {
            let Some(found) = primitive_literal_kind(literal) else {
                return Err(());
            };
            let Some(expected) =
                primitive_arithmetic_literal_expected_type(operator, left_type, found)
            else {
                // A concrete non-arithmetic left operand (`Byte`/`Char`/
                // `Bool`): a literal of that same primitive still forms the
                // operation, so the operator's own diagnostic reports;
                // other literals mismatch the operand type first — integer
                // literals do not check against `Byte`/`Char` (spec 6.8.2).
                if !is_arithmetic_primitive(left_type)
                    && matches!(left_type, PrimTy::Byte | PrimTy::Char | PrimTy::Bool)
                {
                    let same_primitive_literal = matches!(
                        (left_type, found),
                        (PrimTy::Byte, PrimitiveLiteralKind::Byte)
                            | (PrimTy::Char, PrimitiveLiteralKind::Character)
                            | (PrimTy::Bool, PrimitiveLiteralKind::Bool)
                    );
                    if same_primitive_literal {
                        self.report_operator_not_supported(
                            expression,
                            operator,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    } else {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected: left_type,
                                found,
                            },
                        });
                    }
                    return Ok(LocalType::Concrete(left_type));
                }
                if is_arithmetic_primitive(left_type) {
                    // The literal kinds the operator family never accepts
                    // (`Bool`/`Byte`/`Char` literals) mismatch the numeric
                    // left operand's type directly.
                    self.errors.push(PrimitiveBodyError {
                        node: right.hir_id,
                        kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                            expected: left_type,
                            found,
                        },
                    });
                    return Ok(LocalType::Concrete(left_type));
                }
                return Err(());
            };
            self.check_annotated_literal(expected, literal, found, right.hir_id);
            // The built-in operator's result is determined by the synthesized
            // left operand, including after a literal type or range error.
            return Ok(LocalType::Concrete(left_type));
        }

        // `p + x` with a concretely typed left operand resolves an
        // unresolved literal variable on the right to that type — the
        // symmetric rule for the left-side literal-variable branch.
        if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(right).ok() {
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if variable.resolved.is_none() {
                match primitive_arithmetic_result(operator, left_type, left_type) {
                    PrimitiveArithmeticResult::Type(_) => {
                        self.resolve_literal_variable(id, left_type)?;
                        return Ok(LocalType::Concrete(left_type));
                    }
                    _ => return Err(()),
                }
            }
        }

        if let Ok(error_type @ LocalType::Error(_)) = self.check_operand_local_type(right) {
            // `!` coerces to the concrete left operand's type — the
            // operator validates as if both operands had it. A
            // diagnostic-backed error propagates the same way; either
            // beats gating, which would discard diagnostics the body
            // already produced.
            return match primitive_arithmetic_result(operator, left_type, left_type) {
                PrimitiveArithmeticResult::Type(_) => Ok(error_type),
                _ => {
                    self.report_operator_not_supported(
                        expression,
                        operator,
                        PrimitiveOperatorOperand::Concrete(left_type),
                    );
                    Ok(error_type)
                }
            };
        }
        let right_type = self
            .check_operand_local_type(right)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .ok_or(())?;

        match primitive_arithmetic_result(operator, left_type, right_type) {
            PrimitiveArithmeticResult::Type(result) => Ok(LocalType::Concrete(result)),
            PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                });
                // Primitive arithmetic synthesizes its result from the left
                // operand, so recover with that type after a right mismatch.
                Ok(LocalType::Concrete(left_type))
            }
            PrimitiveArithmeticResult::Unsupported => {
                // Both operand types are concrete primitives, so the gate
                // is only the operator's own definition (spec 6.8.2): the
                // right operand first checks against the left operand's
                // type, then arithmetic on the non-numeric primitives
                // (`Byte`/`Char`/`Bool`) is the operator diagnostic.
                if left_type != right_type {
                    self.errors.push(PrimitiveBodyError {
                        node: right.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                            expected: left_type,
                            found: right_type,
                        },
                    });
                } else {
                    self.report_operator_not_supported(
                        expression,
                        operator,
                        PrimitiveOperatorOperand::Concrete(left_type),
                    );
                }
                Ok(LocalType::Concrete(left_type))
            }
        }
    }

    fn check_remainder(
        &mut self,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        if let (
            ExprKind::Lit(left_literal @ Lit::Int { .. }),
            ExprKind::Lit(right_literal @ Lit::Int { .. }),
        ) = (left.kind, right.kind)
        {
            let local_type = self.local_type_for_unannotated_literal(
                left_literal,
                PrimitiveLiteralKind::Integer,
                left.hir_id,
            );
            let LocalType::LiteralVariable(id) = local_type else {
                return Err(());
            };
            self.add_integer_literal_constraint(id, right_literal, right.hir_id)?;
            return Ok(local_type);
        }

        if let ExprKind::Lit(literal) = left.kind {
            let Some(kind @ (PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint)) =
                primitive_literal_kind(literal)
            else {
                return Err(());
            };
            // `1 % x` joins the literal as a constraint site on the
            // unresolved integer literal variable, like `x % 1`.
            if kind == PrimitiveLiteralKind::Integer
                && let Some(LocalType::LiteralVariable(other)) =
                    self.check_operand_local_type(right).ok()
                && self.literal_variables.get(other).is_some_and(|v| {
                    v.resolved.is_none() && v.kind == PrimitiveLiteralKind::Integer
                })
            {
                self.add_integer_literal_constraint(other, literal, left.hir_id)?;
                return Ok(LocalType::LiteralVariable(other));
            }
            let right_type = self
                .check_operand_local_type(right)
                .ok()
                .and_then(|local_type| self.concrete_local_type(local_type))
                .ok_or(())?;
            if !is_arithmetic_primitive(right_type) {
                return Err(());
            }

            let local_type = self.local_type_for_unannotated_literal(literal, kind, left.hir_id);
            if literal_family_accepts(kind, right_type) {
                let LocalType::LiteralVariable(id) = local_type else {
                    return Err(());
                };
                self.resolve_literal_variable(id, right_type)?;
                if !is_integer_primitive(right_type) {
                    self.report_unsupported_float_remainder(expression, right_type);
                }
            } else {
                let expected = match kind {
                    PrimitiveLiteralKind::Integer => PrimTy::I64,
                    PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
                    PrimitiveLiteralKind::Bool
                    | PrimitiveLiteralKind::Byte
                    | PrimitiveLiteralKind::Character => unreachable!(),
                };
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected,
                        found: right_type,
                    },
                });
                // A floating literal selects the float remainder operator
                // family even when the right path fails its family check.
                if kind == PrimitiveLiteralKind::FloatingPoint {
                    self.errors.push(PrimitiveBodyError {
                        node: expression,
                        kind: PrimitiveBodyErrorKind::OperatorNotSupported {
                            operator: BinOp::Rem,
                            operand: PrimitiveOperatorOperand::FloatingPointLiteral,
                        },
                    });
                }
            }
            return Ok(local_type);
        }

        // `x % path` with a concretely typed operand resolves an unresolved
        // integer literal variable to the operand's type — the `x = x % path`
        // desugar does the same. Float variables stay gated because the
        // remainder has no float implementation.
        if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(left).ok() {
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            let variable_kind = variable.kind;
            let variable_unresolved = variable.resolved.is_none();
            if variable_unresolved {
                if let ExprKind::Lit(literal) = right.kind {
                    if variable_kind != PrimitiveLiteralKind::Integer {
                        return Err(());
                    }
                    self.add_integer_literal_constraint(id, literal, right.hir_id)?;
                    return Ok(LocalType::LiteralVariable(id));
                }
                if let Some(right_type) = self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                {
                    if variable_kind != PrimitiveLiteralKind::Integer
                        || !is_integer_primitive(right_type)
                    {
                        return Err(());
                    }
                    self.resolve_literal_variable(id, right_type)?;
                    return Ok(LocalType::LiteralVariable(id));
                }
                // `x % y` merges two unresolved integer literal variables.
                if variable_kind == PrimitiveLiteralKind::Integer
                    && let Some(LocalType::LiteralVariable(other)) =
                        self.check_operand_local_type(right).ok()
                {
                    if self
                        .literal_variables
                        .get(other)
                        .is_some_and(|v| v.resolved.is_none())
                    {
                        self.merge_literal_variables(id, other)?;
                        return Ok(LocalType::LiteralVariable(id));
                    }
                }
                return Err(());
            }
        }

        let left_type = self
            .check_operand_local_type(left)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .ok_or(())?;
        if !is_arithmetic_primitive(left_type) {
            // `%` is arithmetic, so the non-numeric primitives report the
            // operator's own diagnostic (spec 6.8.2) — but only once the
            // right operand is known to carry the same type.
            if matches!(left_type, PrimTy::Byte | PrimTy::Char | PrimTy::Bool) {
                if let ExprKind::Lit(literal) = right.kind
                    && let Some(found) = primitive_literal_kind(literal)
                {
                    // A literal right operand checks against the left
                    // operand's type first (spec 6.8.2): the same-primitive
                    // literal forms the operation, so the operator's own
                    // diagnostic reports; other literals mismatch — integer
                    // literals do not check against `Byte`/`Char`.
                    let same_primitive_literal = matches!(
                        (left_type, found),
                        (PrimTy::Byte, PrimitiveLiteralKind::Byte)
                            | (PrimTy::Char, PrimitiveLiteralKind::Character)
                            | (PrimTy::Bool, PrimitiveLiteralKind::Bool)
                    );
                    if same_primitive_literal {
                        self.report_operator_not_supported(
                            expression,
                            BinOp::Rem,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    } else {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected: left_type,
                                found,
                            },
                        });
                    }
                    return Ok(LocalType::Concrete(left_type));
                }
                let right_type = self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type));
                if let Some(right_type) = right_type {
                    if right_type != left_type {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                expected: left_type,
                                found: right_type,
                            },
                        });
                    } else {
                        self.report_operator_not_supported(
                            expression,
                            BinOp::Rem,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    }
                    return Ok(LocalType::Concrete(left_type));
                }
            }
            return Err(());
        }

        if let ExprKind::Lit(literal) = right.kind {
            let Some(found) = primitive_literal_kind(literal) else {
                return Err(());
            };
            if !matches!(
                found,
                PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
            ) {
                return Err(());
            }
            self.check_annotated_literal(left_type, literal, found, right.hir_id);
        } else {
            // `p % x` resolves an unresolved integer literal variable on
            // the right to the concrete left operand's type.
            if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(right).ok()
            {
                let Some(variable) = self.literal_variables.get(id) else {
                    return Err(());
                };
                if variable.resolved.is_none() {
                    if variable.kind != PrimitiveLiteralKind::Integer
                        || !is_integer_primitive(left_type)
                    {
                        return Err(());
                    }
                    self.resolve_literal_variable(id, left_type)?;
                }
            }
            let right_type = self
                .check_operand_local_type(right)
                .ok()
                .and_then(|local_type| self.concrete_local_type(local_type))
                .ok_or(())?;
            if !is_arithmetic_primitive(right_type) {
                return Err(());
            }
            if left_type != right_type {
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: left_type,
                        found: right_type,
                    },
                });
            }
        }

        if !is_integer_primitive(left_type) {
            self.report_unsupported_float_remainder(expression, left_type);
        }
        Ok(LocalType::Concrete(left_type))
    }

    fn report_unsupported_float_remainder(&mut self, node: HirId, operand: PrimTy) {
        self.report_operator_not_supported(
            node,
            BinOp::Rem,
            PrimitiveOperatorOperand::Concrete(operand),
        );
    }

    fn check_wrapping(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        if let (
            ExprKind::Lit(left_literal @ Lit::Int { .. }),
            ExprKind::Lit(right_literal @ Lit::Int { .. }),
        ) = (left.kind, right.kind)
        {
            let local_type = self.local_type_for_unannotated_literal(
                left_literal,
                PrimitiveLiteralKind::Integer,
                left.hir_id,
            );
            let LocalType::LiteralVariable(id) = local_type else {
                return Err(());
            };
            self.add_integer_literal_constraint(id, right_literal, right.hir_id)?;
            return Ok(local_type);
        }

        if let ExprKind::Lit(literal) = left.kind {
            if primitive_literal_kind(literal) != Some(PrimitiveLiteralKind::Integer) {
                return Err(());
            }
            // `1 +% x` joins the literal as a constraint site on the
            // unresolved integer literal variable, like `x +% 1`.
            if let Some(LocalType::LiteralVariable(other)) =
                self.check_operand_local_type(right).ok()
                && self.literal_variables.get(other).is_some_and(|v| {
                    v.resolved.is_none() && v.kind == PrimitiveLiteralKind::Integer
                })
            {
                self.add_integer_literal_constraint(other, literal, left.hir_id)?;
                return Ok(LocalType::LiteralVariable(other));
            }
            let right_type = self
                .check_operand_local_type(right)
                .ok()
                .and_then(|local_type| self.concrete_local_type(local_type))
                .ok_or(())?;
            let local_type = self.local_type_for_unannotated_literal(
                literal,
                PrimitiveLiteralKind::Integer,
                left.hir_id,
            );
            let LocalType::LiteralVariable(id) = local_type else {
                return Err(());
            };

            return match primitive_wrapping_literal_left_result(
                operator,
                PrimitiveLiteralKind::Integer,
                right_type,
            ) {
                PrimitiveArithmeticResult::Type(expected) => {
                    self.resolve_literal_variable(id, expected)?;
                    Ok(local_type)
                }
                PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                    self.errors.push(PrimitiveBodyError {
                        node: right.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                    });
                    // Keep the left integer literal unresolved so a later
                    // annotation or tail can still constrain its type.
                    Ok(local_type)
                }
                PrimitiveArithmeticResult::Unsupported => Err(()),
            };
        }

        // `x wrapping+ path` resolves an unresolved integer literal
        // variable to the operand's type, as the wrapping desugar does.
        if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(left).ok() {
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if variable.resolved.is_none() {
                if variable.kind != PrimitiveLiteralKind::Integer {
                    return Err(());
                }
                if let ExprKind::Lit(literal) = right.kind {
                    self.add_integer_literal_constraint(id, literal, right.hir_id)?;
                    return Ok(LocalType::LiteralVariable(id));
                }
                if let Some(right_type) = self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                {
                    return match primitive_wrapping_literal_left_result(
                        operator,
                        PrimitiveLiteralKind::Integer,
                        right_type,
                    ) {
                        PrimitiveArithmeticResult::Type(expected) => {
                            self.resolve_literal_variable(id, expected)?;
                            Ok(LocalType::LiteralVariable(id))
                        }
                        _ => Err(()),
                    };
                }
                // `x +% y` merges two unresolved integer literal variables.
                if let Some(LocalType::LiteralVariable(other)) =
                    self.check_operand_local_type(right).ok()
                {
                    if self
                        .literal_variables
                        .get(other)
                        .is_some_and(|v| v.resolved.is_none())
                    {
                        self.merge_literal_variables(id, other)?;
                        return Ok(LocalType::LiteralVariable(id));
                    }
                }
                return Err(());
            }
        }

        let left_type = self
            .check_operand_local_type(left)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;
        if let ExprKind::Lit(literal) = right.kind {
            let Some(found) = primitive_literal_kind(literal) else {
                return Err(());
            };
            if !is_integer_primitive(left_type) || found != PrimitiveLiteralKind::Integer {
                // Wrapping arithmetic is integer-only (spec 6.8.3), so a
                // non-integer left operand reaches the operator's own
                // diagnostic once the literal right operand checks against
                // its type — the same ordering as plain arithmetic.
                if matches!(left_type, PrimTy::Byte | PrimTy::Char | PrimTy::Bool) {
                    let same_primitive_literal = matches!(
                        (left_type, found),
                        (PrimTy::Byte, PrimitiveLiteralKind::Byte)
                            | (PrimTy::Char, PrimitiveLiteralKind::Character)
                            | (PrimTy::Bool, PrimitiveLiteralKind::Bool)
                    );
                    if same_primitive_literal {
                        self.report_operator_not_supported(
                            expression,
                            operator,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    } else {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected: left_type,
                                found,
                            },
                        });
                    }
                    return Ok(LocalType::Concrete(left_type));
                }
                return Err(());
            }
            self.check_annotated_literal(left_type, literal, found, right.hir_id);
            return Ok(LocalType::Concrete(left_type));
        }
        // `p +% x` resolves an unresolved integer literal variable on the
        // right to the concrete left operand's type.
        if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(right).ok() {
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if variable.resolved.is_none() {
                if variable.kind != PrimitiveLiteralKind::Integer
                    || !is_integer_primitive(left_type)
                {
                    return Err(());
                }
                self.resolve_literal_variable(id, left_type)?;
            }
        }
        let right_type = self
            .check_operand_local_type(right)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;

        // Operand typing for primitive numeric, Byte, and Bool left sides is
        // left-directed. Char reaches the missing-trait operator diagnostic
        // without a synthetic right-type mismatch.
        if left_type != right_type && left_type != PrimTy::Char {
            self.errors.push(PrimitiveBodyError {
                node: right.hir_id,
                kind: PrimitiveBodyErrorKind::TypeMismatch {
                    expected: left_type,
                    found: right_type,
                },
            });
        }
        if !is_integer_primitive(left_type) {
            self.report_operator_not_supported(
                expression,
                operator,
                PrimitiveOperatorOperand::Concrete(left_type),
            );
        }
        Ok(LocalType::Concrete(left_type))
    }

    fn check_bitwise(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        if let ExprKind::Lit(literal) = left.kind {
            if primitive_literal_kind(literal) == Some(PrimitiveLiteralKind::Byte) {
                if let ExprKind::Lit(right_literal) = right.kind {
                    let Some(kind) = primitive_literal_kind(right_literal) else {
                        return Err(());
                    };
                    if kind == PrimitiveLiteralKind::Integer {
                        self.check_annotated_literal(
                            PrimTy::Byte,
                            right_literal,
                            PrimitiveLiteralKind::Integer,
                            right.hir_id,
                        );
                        return Ok(LocalType::Concrete(PrimTy::Byte));
                    }
                    if matches!(
                        kind,
                        PrimitiveLiteralKind::Bool
                            | PrimitiveLiteralKind::Character
                            | PrimitiveLiteralKind::FloatingPoint
                    ) {
                        self.check_annotated_literal(
                            PrimTy::Byte,
                            right_literal,
                            kind,
                            right.hir_id,
                        );
                        return Ok(LocalType::Concrete(PrimTy::Byte));
                    }
                    return match primitive_bitwise_byte_literal_pair_result(operator, kind) {
                        PrimitiveArithmeticResult::Type(result) => Ok(LocalType::Concrete(result)),
                        PrimitiveArithmeticResult::TypeMismatch { .. }
                        | PrimitiveArithmeticResult::Unsupported => Err(()),
                    };
                }

                let right_type = self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                    .filter(|primitive| supports_primitive_literal(*primitive))
                    .ok_or(())?;

                return match primitive_bitwise_byte_literal_left_result(operator, right_type) {
                    PrimitiveArithmeticResult::Type(result) => Ok(LocalType::Concrete(result)),
                    PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                        });
                        Ok(LocalType::Concrete(PrimTy::Byte))
                    }
                    PrimitiveArithmeticResult::Unsupported => Err(()),
                };
            }

            if primitive_literal_kind(literal) != Some(PrimitiveLiteralKind::Integer) {
                if primitive_literal_kind(literal) == Some(PrimitiveLiteralKind::Bool) {
                    let ExprKind::Lit(right_literal) = right.kind else {
                        return Err(());
                    };
                    let Some(right_kind) = primitive_literal_kind(right_literal) else {
                        return Err(());
                    };
                    if !primitive_bitwise_bool_literal_pair_supported(operator, right_kind) {
                        return Err(());
                    }

                    // Bool has no bitwise operators. Keep the direct literal
                    // pair in the supported diagnostic slice and recover it
                    // as Bool for annotations, following locals, and tails.
                    self.report_operator_not_supported(
                        expression,
                        operator,
                        PrimitiveOperatorOperand::Concrete(PrimTy::Bool),
                    );
                    return Ok(LocalType::Concrete(PrimTy::Bool));
                }
                if primitive_literal_kind(literal) == Some(PrimitiveLiteralKind::Character) {
                    let ExprKind::Lit(right_literal) = right.kind else {
                        let right_local_type = self.check_operand_local_type(right)?;
                        let eligible_unannotated_literal_path =
                            self.is_eligible_unannotated_literal_path(right);
                        let eligible_resolved_computed_literal_path =
                            self.is_eligible_resolved_computed_literal_path(right);
                        let eligible_unannotated_integer_bitwise_pair_path =
                            self.is_eligible_unannotated_integer_bitwise_pair_path(right);
                        let eligible_unannotated_integer_addition_pair_path =
                            self.is_eligible_unannotated_integer_addition_pair_path(right);
                        let eligible_unannotated_integer_subtraction_pair_path =
                            self.is_eligible_unannotated_integer_subtraction_pair_path(right);
                        let eligible_unannotated_integer_multiplication_pair_path =
                            self.is_eligible_unannotated_integer_multiplication_pair_path(right);
                        let eligible_unannotated_integer_division_pair_path =
                            self.is_eligible_unannotated_integer_division_pair_path(right);
                        let eligible_unannotated_integer_remainder_pair_path =
                            self.is_eligible_unannotated_integer_remainder_pair_path(right);
                        let eligible_unannotated_integer_wrapping_pair_path =
                            self.is_eligible_unannotated_integer_wrapping_pair_path(right);
                        let right_type = self
                            .concrete_local_type(right_local_type)
                            .filter(|primitive| supports_primitive_literal(*primitive));
                        if let Some(right_type) = right_type {
                            if matches!(right_local_type, LocalType::LiteralVariable(_))
                                && !eligible_unannotated_literal_path
                                && !eligible_resolved_computed_literal_path
                                && !eligible_unannotated_integer_bitwise_pair_path
                                && !eligible_unannotated_integer_addition_pair_path
                                && !eligible_unannotated_integer_subtraction_pair_path
                                && !eligible_unannotated_integer_multiplication_pair_path
                                && !eligible_unannotated_integer_division_pair_path
                                && !eligible_unannotated_integer_remainder_pair_path
                                && !eligible_unannotated_integer_wrapping_pair_path
                            {
                                return Err(());
                            }
                            self.errors.push(PrimitiveBodyError {
                                node: expression,
                                kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                                    operator,
                                    left: PrimTy::Char,
                                    right: right_type,
                                },
                            });
                            return Ok(LocalType::Concrete(PrimTy::Char));
                        }

                        if !eligible_unannotated_literal_path
                            && !eligible_unannotated_integer_bitwise_pair_path
                            && !eligible_unannotated_integer_addition_pair_path
                            && !eligible_unannotated_integer_subtraction_pair_path
                            && !eligible_unannotated_integer_multiplication_pair_path
                            && !eligible_unannotated_integer_division_pair_path
                            && !eligible_unannotated_integer_remainder_pair_path
                            && !eligible_unannotated_integer_wrapping_pair_path
                        {
                            return Err(());
                        }
                        let LocalType::LiteralVariable(id) = right_local_type else {
                            return Err(());
                        };
                        let diagnostic_index =
                            self.errors.len() + self.pending_operator_trait_count;
                        self.pending_operator_trait_count += 1;
                        let Some(variable) = self.literal_variables.get_mut(id) else {
                            return Err(());
                        };
                        if !can_defer_char_literal_path_trait(
                            variable.kind,
                            variable.additional_site.is_some(),
                            eligible_unannotated_literal_path,
                            eligible_unannotated_integer_bitwise_pair_path
                                || eligible_unannotated_integer_addition_pair_path
                                || eligible_unannotated_integer_subtraction_pair_path
                                || eligible_unannotated_integer_multiplication_pair_path
                                || eligible_unannotated_integer_division_pair_path
                                || eligible_unannotated_integer_remainder_pair_path
                                || eligible_unannotated_integer_wrapping_pair_path,
                        ) {
                            return Err(());
                        }
                        variable
                            .pending_operator_traits
                            .push(PendingOperatorTraitSite {
                                operator,
                                expression,
                                diagnostic_index,
                            });
                        return Ok(LocalType::Concrete(PrimTy::Char));
                    };
                    let Some(right_kind) = primitive_literal_kind(right_literal) else {
                        return Err(());
                    };
                    if !primitive_bitwise_char_literal_pair_supported(operator, right_kind) {
                        return Err(());
                    }

                    let right_type = match right_kind {
                        PrimitiveLiteralKind::Character => PrimTy::Char,
                        PrimitiveLiteralKind::Bool => PrimTy::Bool,
                        PrimitiveLiteralKind::Byte => PrimTy::Byte,
                        PrimitiveLiteralKind::Integer => {
                            self.check_annotated_literal(
                                PrimTy::I64,
                                right_literal,
                                PrimitiveLiteralKind::Integer,
                                right.hir_id,
                            );
                            PrimTy::I64
                        }
                        PrimitiveLiteralKind::FloatingPoint => {
                            let expected =
                                primitive_bitwise_char_float_literal_rhs_type(operator).ok_or(())?;
                            self.check_annotated_literal(
                                expected,
                                right_literal,
                                PrimitiveLiteralKind::FloatingPoint,
                                right.hir_id,
                            );
                            expected
                        }
                    };

                    // Char bitwise operators use trait selection. No
                    // BitAnd, BitOr, or BitXor implementation exists for
                    // these pairs. Char-left numeric literals cannot be
                    // constrained by the failed trait obligation, so they
                    // default to I64 or F64 and are range-checked before
                    // retaining Char as the recovery result.
                    self.errors.push(PrimitiveBodyError {
                        node: expression,
                        kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                            operator,
                            left: PrimTy::Char,
                            right: right_type,
                        },
                    });
                    return Ok(LocalType::Concrete(PrimTy::Char));
                }
                return Err(());
            }
            if let ExprKind::Lit(right_literal) = right.kind {
                let Some(right_kind) = primitive_literal_kind(right_literal) else {
                    return Err(());
                };
                if !primitive_bitwise_integer_literal_pair_supported(operator, right_kind) {
                    return Err(());
                }

                let local_type = self.local_type_for_unannotated_literal(
                    literal,
                    PrimitiveLiteralKind::Integer,
                    left.hir_id,
                );
                let LocalType::LiteralVariable(id) = local_type else {
                    return Err(());
                };
                self.add_integer_literal_constraint(id, right_literal, right.hir_id)?;
                return Ok(local_type);
            }

            // `1 & x` joins the literal as a constraint site on the
            // unresolved integer literal variable, like `x & 1`.
            if let Some(LocalType::LiteralVariable(other)) =
                self.check_operand_local_type(right).ok()
                && self.literal_variables.get(other).is_some_and(|v| {
                    v.resolved.is_none() && v.kind == PrimitiveLiteralKind::Integer
                })
            {
                self.add_integer_literal_constraint(other, literal, left.hir_id)?;
                return Ok(LocalType::LiteralVariable(other));
            }

            let right_type = self
                .check_operand_local_type(right)
                .ok()
                .and_then(|local_type| self.concrete_local_type(local_type))
                .filter(|primitive| supports_primitive_literal(*primitive))
                .ok_or(())?;
            let local_type = self.local_type_for_unannotated_literal(
                literal,
                PrimitiveLiteralKind::Integer,
                left.hir_id,
            );
            let LocalType::LiteralVariable(id) = local_type else {
                return Err(());
            };

            return match primitive_bitwise_literal_left_result(operator, right_type) {
                PrimitiveArithmeticResult::Type(expected) => {
                    self.resolve_literal_variable(id, expected)?;
                    Ok(local_type)
                }
                PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                    self.errors.push(PrimitiveBodyError {
                        node: right.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                    });
                    // Keep the left integer literal unresolved so a later
                    // annotation or tail can still constrain its type.
                    Ok(local_type)
                }
                PrimitiveArithmeticResult::Unsupported => Err(()),
            };
        }

        // `x & path` resolves an unresolved integer literal variable to the
        // operand's type; a literal right side joins it as a constraint
        // site. Bool and float variables stay gated — they have no bitwise
        // operators to fall back on.
        if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(left).ok() {
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if variable.resolved.is_none() {
                if variable.kind != PrimitiveLiteralKind::Integer {
                    return Err(());
                }
                if let ExprKind::Lit(literal) = right.kind {
                    self.add_integer_literal_constraint(id, literal, right.hir_id)?;
                    return Ok(LocalType::LiteralVariable(id));
                }
                if let Some(right_type) = self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                {
                    return match primitive_bitwise_literal_left_result(operator, right_type) {
                        PrimitiveArithmeticResult::Type(expected) => {
                            self.resolve_literal_variable(id, expected)?;
                            Ok(LocalType::LiteralVariable(id))
                        }
                        _ => Err(()),
                    };
                }
                // `x & y` merges two unresolved integer literal variables.
                if let Some(LocalType::LiteralVariable(other)) =
                    self.check_operand_local_type(right).ok()
                {
                    if self
                        .literal_variables
                        .get(other)
                        .is_some_and(|v| v.resolved.is_none())
                    {
                        self.merge_literal_variables(id, other)?;
                        return Ok(LocalType::LiteralVariable(id));
                    }
                }
                return Err(());
            }
        }

        let left_type = self
            .check_operand_local_type(left)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;

        if let ExprKind::Lit(literal) = right.kind {
            match primitive_literal_kind(literal) {
                Some(PrimitiveLiteralKind::Integer) => {
                    if is_integer_primitive(left_type)
                        || matches!(
                            left_type,
                            PrimTy::Byte | PrimTy::Bool | PrimTy::F32 | PrimTy::F64
                        )
                    {
                        self.check_annotated_literal(
                            left_type,
                            literal,
                            PrimitiveLiteralKind::Integer,
                            right.hir_id,
                        );
                        if matches!(left_type, PrimTy::Bool | PrimTy::F32 | PrimTy::F64) {
                            self.report_operator_not_supported(
                                expression,
                                operator,
                                PrimitiveOperatorOperand::Concrete(left_type),
                            );
                        }
                        return Ok(LocalType::Concrete(left_type));
                    }

                    if left_type == PrimTy::Char {
                        // Char follows the trait-selection rule for bitwise operators.
                        // No Char implementation can constrain this synthesized integer
                        // literal, so it defaults to I64 and is range-checked there.
                        self.check_annotated_literal(
                            PrimTy::I64,
                            literal,
                            PrimitiveLiteralKind::Integer,
                            right.hir_id,
                        );
                        self.errors.push(PrimitiveBodyError {
                            node: expression,
                            kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                                operator,
                                left: PrimTy::Char,
                                right: PrimTy::I64,
                            },
                        });
                        return Ok(LocalType::Concrete(PrimTy::Char));
                    }

                    return Err(());
                }
                Some(PrimitiveLiteralKind::Byte) => {
                    if left_type == PrimTy::Char {
                        self.errors.push(PrimitiveBodyError {
                            node: expression,
                            kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                                operator,
                                left: left_type,
                                right: PrimTy::Byte,
                            },
                        });
                    } else {
                        self.check_annotated_literal(
                            left_type,
                            literal,
                            PrimitiveLiteralKind::Byte,
                            right.hir_id,
                        );
                        if matches!(left_type, PrimTy::Bool | PrimTy::F32 | PrimTy::F64) {
                            self.report_operator_not_supported(
                                expression,
                                operator,
                                PrimitiveOperatorOperand::Concrete(left_type),
                            );
                        }
                    }
                    return Ok(LocalType::Concrete(left_type));
                }
                Some(
                    kind @ (PrimitiveLiteralKind::Bool
                    | PrimitiveLiteralKind::Character
                    | PrimitiveLiteralKind::FloatingPoint),
                ) => {
                    if left_type == PrimTy::Char {
                        let right_type = match kind {
                            PrimitiveLiteralKind::Bool => PrimTy::Bool,
                            PrimitiveLiteralKind::Character => PrimTy::Char,
                            PrimitiveLiteralKind::FloatingPoint => {
                                primitive_bitwise_char_float_literal_rhs_type(operator).ok_or(())?
                            }
                            PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::Byte => {
                                unreachable!()
                            }
                        };
                        if kind == PrimitiveLiteralKind::FloatingPoint {
                            self.check_annotated_literal(right_type, literal, kind, right.hir_id);
                        }
                        self.errors.push(PrimitiveBodyError {
                            node: expression,
                            kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                                operator,
                                left: left_type,
                                right: right_type,
                            },
                        });
                        return Ok(LocalType::Concrete(left_type));
                    }
                    if left_type != PrimTy::Bool
                        && left_type != PrimTy::Byte
                        && !is_integer_primitive(left_type)
                        && !matches!(left_type, PrimTy::F32 | PrimTy::F64)
                    {
                        return Err(());
                    }
                    self.check_annotated_literal(left_type, literal, kind, right.hir_id);
                    if matches!(left_type, PrimTy::Bool | PrimTy::F32 | PrimTy::F64) {
                        self.report_operator_not_supported(
                            expression,
                            operator,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    }
                    return Ok(LocalType::Concrete(left_type));
                }
                _ => return Err(()),
            }
        }

        // `p & x` resolves an unresolved integer literal variable on the
        // right to the concrete left operand's type.
        if let Some(LocalType::LiteralVariable(id)) = self.check_operand_local_type(right).ok() {
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if variable.resolved.is_none() {
                if variable.kind != PrimitiveLiteralKind::Integer
                    || (!is_integer_primitive(left_type) && left_type != PrimTy::Byte)
                {
                    return Err(());
                }
                self.resolve_literal_variable(id, left_type)?;
            }
        }

        let right_type = self
            .check_operand_local_type(right)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;

        if is_integer_primitive(left_type) || left_type == PrimTy::Byte {
            if left_type != right_type {
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: left_type,
                        found: right_type,
                    },
                });
            }
            return Ok(LocalType::Concrete(left_type));
        }

        if matches!(left_type, PrimTy::Bool | PrimTy::F32 | PrimTy::F64) {
            if left_type != right_type {
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: left_type,
                        found: right_type,
                    },
                });
            }
            self.report_operator_not_supported(
                expression,
                operator,
                PrimitiveOperatorOperand::Concrete(left_type),
            );
            return Ok(LocalType::Concrete(left_type));
        }

        if left_type == PrimTy::Char {
            self.errors.push(PrimitiveBodyError {
                node: expression,
                kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                    operator,
                    left: left_type,
                    right: right_type,
                },
            });
            return Ok(LocalType::Concrete(left_type));
        }

        Err(())
    }

    fn check_shift(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
        expression: HirId,
        allow_non_integer_rhs_mismatch: bool,
    ) -> Result<LocalType, ()> {
        let left_type = if let ExprKind::Lit(literal) = left.kind {
            let Some(kind) = primitive_literal_kind(literal) else {
                return Err(());
            };
            if !primitive_shift_left_literal_supported(kind) {
                return Err(());
            }
            match kind {
                PrimitiveLiteralKind::Byte => LocalType::Concrete(PrimTy::Byte),
                PrimitiveLiteralKind::Integer => {
                    self.local_type_for_unannotated_literal(literal, kind, left.hir_id)
                }
                _ => return Err(()),
            }
        } else {
            // `x << count` keeps an unresolved integer literal variable as
            // the result — the variable resolves through an annotation or
            // the function tail, like `x % 1`.
            match self.check_operand_local_type(left) {
                Ok(local_type @ LocalType::LiteralVariable(id))
                    if self.literal_variables.get(id).is_some_and(|v| {
                        v.resolved.is_none() && v.kind == PrimitiveLiteralKind::Integer
                    }) =>
                {
                    local_type
                }
                _ => {
                    let local_type = self
                        .check_operand_local_type(left)
                        .ok()
                        .and_then(|local_type| self.concrete_local_type(local_type))
                        .filter(|primitive| supports_primitive_literal(*primitive))
                        .ok_or(())?;
                    LocalType::Concrete(local_type)
                }
            }
        };

        if let ExprKind::Lit(literal) = right.kind {
            let Some(kind) = primitive_literal_kind(literal) else {
                return Err(());
            };
            if kind != PrimitiveLiteralKind::Integer && !allow_non_integer_rhs_mismatch {
                return Err(());
            }
            self.check_annotated_literal(PrimTy::U32, literal, kind, right.hir_id);
        } else {
            // `x << c` resolves an unresolved integer literal-variable
            // count to U32 — the shift count's required type — like an
            // annotated `U32` local.
            let right_type = match self.check_operand_local_type(right) {
                Ok(LocalType::LiteralVariable(id))
                    if self.literal_variables.get(id).is_some_and(|v| {
                        v.resolved.is_none() && v.kind == PrimitiveLiteralKind::Integer
                    }) =>
                {
                    self.resolve_literal_variable(id, PrimTy::U32)?;
                    PrimTy::U32
                }
                _ => self
                    .check_operand_local_type(right)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                    .filter(|primitive| supports_primitive_literal(*primitive))
                    .ok_or(())?,
            };
            if right_type != PrimTy::U32 {
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: PrimTy::U32,
                        found: right_type,
                    },
                });
            }
        }

        if let Some(left_type) = self.concrete_local_type(left_type)
            && !is_bitwise_primitive(left_type)
        {
            self.report_operator_not_supported(
                expression,
                operator,
                PrimitiveOperatorOperand::Concrete(left_type),
            );
        }

        // Integer literal left operands remain unresolved until an annotation
        // or the function tail supplies their type. Unlike the shift count,
        // the left operand is not constrained by the U32 right operand.
        Ok(left_type)
    }

    fn report_operator_not_supported(
        &mut self,
        node: HirId,
        operator: BinOp,
        operand: PrimitiveOperatorOperand,
    ) {
        self.errors.push(PrimitiveBodyError {
            node,
            kind: PrimitiveBodyErrorKind::OperatorNotSupported { operator, operand },
        });
    }

    /// Structural identity of two interned composite shapes (spec 5.4,
    /// D-TYPE-02): separate internings of the same tuple or array type
    /// compare equal element-wise — tuples by arity and element types,
    /// arrays by element type and length. Element identity recurses
    /// through composite leaves and compares nominal leaves by `DefId`.
    fn composite_shapes_equal(&self, left: usize, right: usize) -> bool {
        let (Some(left_type), Some(right_type)) = (
            self.composite_types.get(left),
            self.composite_types.get(right),
        ) else {
            return false;
        };
        match (left_type, right_type) {
            (CompositeType::Tuple(left_elems), CompositeType::Tuple(right_elems)) => {
                left_elems.len() == right_elems.len()
                    && left_elems
                        .iter()
                        .zip(right_elems.iter())
                        .all(|(left_elem, right_elem)| {
                            self.local_types_structurally_equal(*left_elem, *right_elem)
                        })
            }
            (
                CompositeType::Array {
                    elem: left_elem,
                    len: left_len,
                },
                CompositeType::Array {
                    elem: right_elem,
                    len: right_len,
                },
            ) => {
                left_len == right_len
                    && self.local_types_structurally_equal(*left_elem, *right_elem)
            }
            _ => false,
        }
    }

    /// Elementwise structural identity of two local types: concrete
    /// primitives compare by type, composites recurse through their
    /// interned shapes, `Str` and nominals compare by identity.
    /// Literal variables never carry a composite shape identity.
    fn local_types_structurally_equal(&self, left: LocalType, right: LocalType) -> bool {
        match (left, right) {
            (LocalType::Concrete(left_prim), LocalType::Concrete(right_prim)) => {
                left_prim == right_prim
            }
            (LocalType::Str, LocalType::Str) => true,
            (LocalType::Nominal(left_def), LocalType::Nominal(right_def)) => left_def == right_def,
            (LocalType::Composite(left_comp), LocalType::Composite(right_comp)) => {
                self.composite_shapes_equal(left_comp, right_comp)
            }
            _ => false,
        }
    }

    /// The compiler-provided `PartialEq` elementwise premise (spec
    /// 5.11.4): every element type must itself implement equality —
    /// primitives and `Str` through their core impls, nested composites
    /// by recursion, nominals only with derived evidence. Literal
    /// variable elements cannot yet witness an impl in this checker.
    fn composite_shape_is_equality_comparable(&self, composite: usize) -> bool {
        let elements: Vec<LocalType> = match self.composite_types.get(composite) {
            Some(CompositeType::Tuple(elements)) => elements.clone(),
            Some(CompositeType::Array { elem, .. }) => vec![*elem],
            None => return false,
        };
        elements.iter().all(|element| match element {
            LocalType::Concrete(_) | LocalType::Str => true,
            LocalType::Nominal(def) => self
                .input
                .partial_eq_nominals
                .is_some_and(|evidence| evidence.contains(def)),
            LocalType::Composite(inner) => self.composite_shape_is_equality_comparable(*inner),
            _ => false,
        })
    }

    fn check_comparison(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
    ) -> Result<LocalType, ()> {
        let left_literal = match left.kind {
            ExprKind::Lit(literal) => primitive_literal_kind(literal).map(|kind| (literal, kind)),
            _ => None,
        };
        let right_literal = match right.kind {
            ExprKind::Lit(literal) => primitive_literal_kind(literal).map(|kind| (literal, kind)),
            _ => None,
        };

        // An unresolved literal variable compared to a same-family literal
        // joins the literal as a constraint site on the variable, like the
        // arithmetic operand slice; the comparison itself yields Bool. Only
        // comparison operators take this path — `check_logical_operand`
        // routes every binary operand here, so an arithmetic `x + 2` must
        // keep its out-of-slice behavior rather than claim a Bool result.
        if !matches!(
            operator,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        ) {
            return Err(());
        }

        // Same-type nominal equality with `PartialEq` evidence yields
        // `Bool` directly: fieldless enum comparisons are discriminant
        // comparisons. The evidence set is populated by the driver only
        // for types whose derivation it validated, so types without the
        // implementation never reach this path — mismatched or
        // evidence-free nominal uses keep gating through the existing
        // unsupported paths.
        if matches!(operator, BinOp::Eq | BinOp::Ne)
            && let (Ok(LocalType::Nominal(left_def)), Ok(LocalType::Nominal(right_def))) = (
                self.check_operand_local_type(left),
                self.check_operand_local_type(right),
            )
            && left_def == right_def
            && self
                .input
                .partial_eq_nominals
                .is_some_and(|evidence| evidence.contains(&left_def))
        {
            return Ok(LocalType::Concrete(PrimTy::Bool));
        }

        // Structural equality on tuples and arrays is a compiler-provided
        // impl (spec 5.11.4): two composite operands of the same shape
        // compare element-wise when every element type itself implements
        // `PartialEq` — primitives and `Str` by their core impls, nested
        // composites by recursion, nominals with derived evidence. The
        // element types are fixed by the containers, so no inference
        // guidance is needed; shapes outside the structural rule —
        // mismatched shapes, evidence-free nominal elements, unresolved
        // literal-composite elements — keep gating exactly like the
        // wider unsupported comparison forms do today.
        if matches!(operator, BinOp::Eq | BinOp::Ne)
            && let (Ok(LocalType::Composite(left_comp)), Ok(LocalType::Composite(right_comp))) = (
                self.check_operand_local_type(left),
                self.check_operand_local_type(right),
            )
            && self.composite_shapes_equal(left_comp, right_comp)
            && self.composite_shape_is_equality_comparable(left_comp)
        {
            return Ok(LocalType::Concrete(PrimTy::Bool));
        }

        // A composite literal compared with an exact composite operand
        // uses that operand as its inference expectation: `pair == (1,
        // true)` resolves the literal leaves element-wise just like the
        // same literal in an annotated `let`. Count and leaf mismatches
        // therefore keep their precise diagnostics rather than falling
        // back to the unsupported-comparison gate.
        if matches!(operator, BinOp::Eq | BinOp::Ne) {
            // Do not evaluate a composite literal in an inference position
            // before the expectation pass below: that would create orphan
            // numeric literal variables (and possibly cross-element noise)
            // whose resolution the expectation itself is supposed to decide.
            let left_composite = if matches!(left.kind, ExprKind::Tuple(_) | ExprKind::Array(_)) {
                None
            } else {
                match self.check_operand_local_type(left) {
                    Ok(LocalType::Composite(index)) => Some(index),
                    _ => None,
                }
            };
            let right_composite = if matches!(right.kind, ExprKind::Tuple(_) | ExprKind::Array(_)) {
                None
            } else {
                match self.check_operand_local_type(right) {
                    Ok(LocalType::Composite(index)) => Some(index),
                    _ => None,
                }
            };
            for (composite, literal) in [(left_composite, right), (right_composite, left)] {
                let Some(composite) = composite else {
                    continue;
                };
                if !matches!(literal.kind, ExprKind::Tuple(_) | ExprKind::Array(_))
                    || !self.composite_shape_is_equality_comparable(composite)
                {
                    continue;
                }
                self.check_composite_expr_expected(literal, LocalType::Composite(composite))?;
                return Ok(LocalType::Concrete(PrimTy::Bool));
            }
        }

        // `Str` operands compare like primitives: all six operators are
        // built-in for `Str` (spec 6.8.7 — `==` byte equality, `<`
        // lexicographic byte order). A `Str` literal or `Str`-typed path
        // qualifies; the right operand is checked against the left's type,
        // so a mismatch is always reported on the right operand except
        // when the left side itself is the non-`Str` one.
        // Nominal-involving equality mismatches diagnose rather than
        // collapsing into the unsupported paths: distinct nominal types
        // can never compare equal, and neither can a nominal against a
        // scalar or literal. Same-type nominals without `PartialEq`
        // evidence still gate silently — that is a missing
        // implementation rather than a type mismatch — and error
        // operands propagate quietly since their own diagnostics
        // already recorded.
        if matches!(operator, BinOp::Eq | BinOp::Ne) {
            // Literal operands never resolve through
            // `check_operand_local_type` — it returns `Err` for them by
            // design — so pair a resolved nominal against the literal
            // spelling directly. `Str` literals are not primitive
            // literals, so they report through the scalar operand.
            let literal_operand = |expression: &'hir Expr<'hir>| match expression.kind {
                ExprKind::Lit(Lit::Str(_)) => Some(NominalMismatchOperand::Scalar(ScalarType::Str)),
                ExprKind::Lit(literal) => {
                    primitive_literal_kind(literal).map(NominalMismatchOperand::Literal)
                }
                _ => None,
            };
            let left_local = self.check_operand_local_type(left);
            let right_local = self.check_operand_local_type(right);
            let literal_pair = match (&left_local, &right_local) {
                (Ok(LocalType::Nominal(expected)), Err(())) => {
                    literal_operand(right).map(|found| (*expected, found))
                }
                (Err(()), Ok(LocalType::Nominal(found))) => {
                    literal_operand(left).map(|operand| (*found, operand))
                }
                _ => None,
            };
            if let Some((expected, found)) = literal_pair {
                self.errors.push(PrimitiveBodyError {
                    node: right.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch { expected, found },
                });
                return Ok(LocalType::Concrete(PrimTy::Bool));
            }
            if let (Ok(left_local), Ok(right_local)) = (left_local, right_local) {
                let mismatch_pair = match (&left_local, &right_local) {
                    (LocalType::Nominal(expected), LocalType::Nominal(found))
                        if expected != found =>
                    {
                        Some((*expected, NominalMismatchOperand::Nominal(*found)))
                    }
                    (LocalType::Nominal(expected), LocalType::Concrete(found)) => Some((
                        *expected,
                        NominalMismatchOperand::Scalar(ScalarType::Primitive(*found)),
                    )),
                    (LocalType::Concrete(expected), LocalType::Nominal(found)) => Some((
                        *found,
                        NominalMismatchOperand::Scalar(ScalarType::Primitive(*expected)),
                    )),
                    (LocalType::Nominal(expected), LocalType::Str) => {
                        Some((*expected, NominalMismatchOperand::Scalar(ScalarType::Str)))
                    }
                    (LocalType::Nominal(expected), LocalType::LiteralVariable(_))
                    | (LocalType::Nominal(expected), LocalType::ErrorLiteralVariable(_)) => {
                        match right.kind {
                            ExprKind::Lit(literal) => primitive_literal_kind(literal)
                                .map(|kind| (*expected, NominalMismatchOperand::Literal(kind))),
                            _ => None,
                        }
                    }
                    (LocalType::LiteralVariable(_), LocalType::Nominal(found))
                    | (LocalType::ErrorLiteralVariable(_), LocalType::Nominal(found)) => {
                        match left.kind {
                            ExprKind::Lit(literal) => primitive_literal_kind(literal)
                                .map(|kind| (*found, NominalMismatchOperand::Literal(kind))),
                            _ => None,
                        }
                    }
                    (LocalType::Str, LocalType::Nominal(found)) => {
                        Some((*found, NominalMismatchOperand::Scalar(ScalarType::Str)))
                    }
                    _ => None,
                };
                if let Some((expected, found)) = mismatch_pair {
                    self.errors.push(PrimitiveBodyError {
                        node: right.hir_id,
                        kind: PrimitiveBodyErrorKind::NominalTypeMismatch { expected, found },
                    });
                    return Ok(LocalType::Concrete(PrimTy::Bool));
                }
            }
        }

        let left_str = matches!(left.kind, ExprKind::Lit(Lit::Str(_)))
            || matches!(self.check_operand_local_type(left), Ok(LocalType::Str));
        let right_str = matches!(right.kind, ExprKind::Lit(Lit::Str(_)))
            || matches!(self.check_operand_local_type(right), Ok(LocalType::Str));
        if left_str || right_str {
            if left_str != right_str {
                // The right operand is checked against the left's type —
                // the mismatch always lands on the right.
                let expected = if left_str {
                    ScalarType::Str
                } else {
                    self.scalar_operand_scalar_type(left)?
                };
                match right.kind {
                    ExprKind::Lit(literal) => {
                        // A literal names its own family — `1 == "a"`
                        // reports `found a string literal`, `s == b"a"`
                        // `found a byte string literal` (`Slice<Byte>`).
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                expected,
                                found: scalar_literal_kind(literal),
                            },
                        });
                    }
                    _ => {
                        let found = match self.check_operand_local_type(right)? {
                            LocalType::Composite(_) | LocalType::Nominal(_) => return Err(()),
                            LocalType::Concrete(found) => ScalarType::Primitive(found),
                            LocalType::Str => ScalarType::Str,
                            LocalType::LiteralVariable(id)
                            | LocalType::ErrorLiteralVariable(id) => {
                                let Some(variable) = self.literal_variables.get(id) else {
                                    return Err(());
                                };
                                ScalarType::Primitive(variable.resolved.unwrap_or_else(|| {
                                    literal_variable_default_type(variable.kind)
                                }))
                            }
                            // Already reported on its own — recover.
                            LocalType::Error(_) => return Ok(LocalType::Concrete(PrimTy::Bool)),
                        };
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarTypeMismatch { expected, found },
                        });
                    }
                }
            }
            for operand in [left, right] {
                if matches!(operand.kind, ExprKind::Lit(Lit::Str(_)))
                    || matches!(self.check_operand_local_type(operand), Ok(LocalType::Str))
                {
                    self.record_expression_type(operand.hir_id, LocalType::Str);
                }
            }
            return Ok(LocalType::Concrete(PrimTy::Bool));
        }

        for (local_type, literal_expression, literal_entry) in [
            (
                self.check_operand_local_type(left).ok(),
                right,
                right_literal,
            ),
            (
                self.check_operand_local_type(right).ok(),
                left,
                left_literal,
            ),
        ] {
            let Some(LocalType::LiteralVariable(id)) = local_type else {
                continue;
            };
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            let variable_kind = variable.kind;
            let variable_unresolved = variable.resolved.is_none();
            if !variable_unresolved {
                continue;
            }
            let Some((literal, kind)) = literal_entry else {
                // `x < path` with a concretely typed operand resolves the
                // variable to the operand's type when the comparison is
                // defined for the pair — the same rule the arithmetic
                // operand slice uses.
                if let Some(path_type) = self
                    .check_operand_local_type(literal_expression)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                {
                    match primitive_comparison_result(operator, path_type, path_type) {
                        PrimitiveComparisonResult::Bool => {
                            // A comparison against a concretely typed
                            // operand the variable's family never unifies
                            // with (spec 6.3) can never hold — `x == b`
                            // with `let x = 1` and a `Bool` `b` mismatches
                            // no matter which integer type `x` later takes.
                            if !literal_family_accepts(variable_kind, path_type) {
                                // The right operand checks against the
                                // left operand's type (N-C-2), so the
                                // mismatch always lands on the right.
                                if literal_expression.hir_id == right.hir_id {
                                    // The variable is on the left: the
                                    // concrete right operand never unifies
                                    // with its family.
                                    self.errors.push(PrimitiveBodyError {
                                        node: right.hir_id,
                                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                                            expected: literal_variable_default_type(variable_kind),
                                            found: path_type,
                                        },
                                    });
                                } else {
                                    // The variable is on the right: it
                                    // checks against the concrete left type.
                                    self.errors.push(PrimitiveBodyError {
                                        node: right.hir_id,
                                        kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                            expected: path_type,
                                            found: variable_kind,
                                        },
                                    });
                                }
                                return Ok(LocalType::Concrete(PrimTy::Bool));
                            }
                            self.resolve_literal_variable(id, path_type)?;
                            return Ok(LocalType::Concrete(PrimTy::Bool));
                        }
                        _ => return Err(()),
                    }
                }
                // `x < y` merges two unresolved literal variables of one
                // kind; the comparison yields Bool either way. Only
                // numeric variables merge — the deferred operator check
                // cannot reject `<` on Bool or Char once resolved.
                if let Some(LocalType::LiteralVariable(other)) =
                    self.check_operand_local_type(literal_expression).ok()
                    && matches!(
                        variable_kind,
                        PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                    )
                    && self
                        .literal_variables
                        .get(other)
                        .is_some_and(|v| v.resolved.is_none())
                {
                    // Cross-family pairs never unify (spec 6.3): an integer
                    // variable only takes integer types, a float variable
                    // only `F32`/`F64` — `x == y` on `let x = 1` /
                    // `let y = 2.5` mismatches no matter the resolutions.
                    let other_kind = self.literal_variables.get(other).map(|v| v.kind);
                    if let Some(other_kind) = other_kind
                        && other_kind != variable_kind
                    {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected: literal_variable_default_type(variable_kind),
                                found: other_kind,
                            },
                        });
                        return Ok(LocalType::Concrete(PrimTy::Bool));
                    }
                    self.merge_literal_variables(id, other)?;
                    return Ok(LocalType::Concrete(PrimTy::Bool));
                }
                return Err(());
            };
            match (variable.kind, kind) {
                (PrimitiveLiteralKind::Integer, PrimitiveLiteralKind::Integer) => {
                    self.add_integer_literal_constraint(id, literal, literal_expression.hir_id)?;
                }
                (PrimitiveLiteralKind::FloatingPoint, PrimitiveLiteralKind::FloatingPoint) => {
                    self.add_float_literal_constraint(id, literal, literal_expression.hir_id)?;
                }
                _ => return Err(()),
            }
            return Ok(LocalType::Concrete(PrimTy::Bool));
        }

        // Re-derive the operand types after the literal-variable pass: an
        // operand evaluated in the loop above (e.g. a call argument in
        // `x == id(x)`) may have resolved the other side's literal
        // variable, so the types are read post-evaluation.
        let left_path_type = self
            .check_operand_local_type(left)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type));
        let right_path_type = self
            .check_operand_local_type(right)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type));

        match (left_path_type, right_path_type, left_literal, right_literal) {
            (Some(left_type), Some(right_type), None, None) => {
                match primitive_comparison_result(operator, left_type, right_type) {
                    PrimitiveComparisonResult::Bool => {}
                    PrimitiveComparisonResult::TypeMismatch { expected, found } => {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                        });
                    }
                    PrimitiveComparisonResult::Unsupported => return Err(()),
                }
            }
            (Some(path_type), None, None, Some((literal, kind))) => {
                self.check_comparison_literal(
                    operator, left, path_type, right, literal, kind, false,
                )?;
            }
            (None, Some(path_type), Some((literal, kind)), None) => {
                self.check_comparison_literal(
                    operator, right, path_type, left, literal, kind, true,
                )?;
            }
            _ => return Err(()),
        }

        // A failed operand comparison still has Bool as its recovered result,
        // so later statements and the tail are checked against the expression
        // type instead of inheriting either operand's type.
        Ok(LocalType::Concrete(PrimTy::Bool))
    }

    fn check_comparison_literal(
        &mut self,
        operator: BinOp,
        path: &'hir Expr<'hir>,
        path_type: PrimTy,
        literal_expression: &'hir Expr<'hir>,
        literal: Lit<'hir>,
        literal_kind: PrimitiveLiteralKind,
        literal_is_left: bool,
    ) -> Result<(), ()> {
        if primitive_comparison_result(operator, path_type, path_type)
            == PrimitiveComparisonResult::Unsupported
        {
            return Err(());
        }

        match primitive_comparison_literal_expected_type(literal_kind, path_type, literal_is_left) {
            Ok(expected) => self.check_annotated_literal(
                expected,
                literal,
                literal_kind,
                literal_expression.hir_id,
            ),
            Err(expected) => {
                // Report a failed left literal at its source location before
                // reporting the later path mismatch.
                self.check_annotated_literal(
                    expected,
                    literal,
                    literal_kind,
                    literal_expression.hir_id,
                );
                self.errors.push(PrimitiveBodyError {
                    node: path.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected,
                        found: path_type,
                    },
                });
            }
        }
        Ok(())
    }

    fn check_logical(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
    ) -> Result<LocalType, ()> {
        if !matches!(operator, BinOp::And | BinOp::Or) {
            return Err(());
        }

        // Typecheck in written order without lowering or reordering the
        // operands, preserving the source operator's short-circuit behavior.
        for operand in [left, right] {
            let operand_type = self.check_logical_operand(operand)?;
            self.check_logical_operand_type(operand, operand_type)?;
        }

        // Both `and` and `or` have Bool result type, including after an
        // operand mismatch, so downstream local and tail checks can recover.
        Ok(LocalType::Concrete(PrimTy::Bool))
    }

    fn check_logical_operand(&mut self, operand: &'hir Expr<'hir>) -> Result<PrimTy, ()> {
        match operand.kind {
            // Nested logical operands recurse so `left and right and left`
            // keeps source order; comparison operands reuse the same
            // bounded comparison checker.
            ExprKind::Binary(operator, left, right)
                if matches!(operator, BinOp::And | BinOp::Or) =>
            {
                self.check_logical(operator, left, right)?;
                Ok(PrimTy::Bool)
            }
            ExprKind::Binary(operator, left, right)
                if matches!(
                    operator,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) =>
            {
                self.check_comparison(operator, left, right)?;
                Ok(PrimTy::Bool)
            }
            // Non-comparison binaries (`not (a + b)`, `flag and a & b`)
            // evaluate through the operand probe — their result is never
            // `Bool`, so the operand-type check reports the mismatch.
            ExprKind::Binary(..) => self.check_logical_operand_probe(operand),
            ExprKind::Lit(Lit::Bool(_)) => {
                self.record_expression_type(operand.hir_id, LocalType::Concrete(PrimTy::Bool));
                Ok(PrimTy::Bool)
            }
            // A non-`Bool` literal in a logical operand position can
            // never hold — `and`/`or`/`not` require `Bool` operands — so
            // `flag and 1` reports the mismatch instead of gating.
            ExprKind::Lit(literal) => {
                if let Some(found) = primitive_literal_kind(literal) {
                    self.errors.push(PrimitiveBodyError {
                        node: operand.hir_id,
                        kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                            expected: PrimTy::Bool,
                            found,
                        },
                    });
                } else {
                    self.errors.push(PrimitiveBodyError {
                        node: operand.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Primitive(PrimTy::Bool),
                            found: scalar_literal_kind(literal),
                        },
                    });
                }
                self.record_expression_type(operand.hir_id, LocalType::Concrete(PrimTy::Bool));
                Ok(PrimTy::Bool)
            }
            // `not` operands recurse into the same operand gate so
            // `enabled and not (value >= 18)` and `not (enabled and value >= 18)`
            // stay in source order; `not not` and other unary operators still
            // reject through the path fallback below.
            ExprKind::Unary(UnOp::Not, operand) => {
                let operand_type = self.check_logical_operand(operand)?;
                self.check_logical_operand_type(operand, operand_type)?;
                Ok(PrimTy::Bool)
            }
            // `if`/`match` logical operands check each branch against the
            // `Bool` the logical position demands — `flag and if c { true }
            // else { false }` behaves like the annotated `let x: Bool = if`.
            ExprKind::If { .. } | ExprKind::Match { .. } => {
                let local_type = self.check_expr_value(operand, PrimTy::Bool)?;
                self.concrete_local_type(local_type).ok_or(())
            }
            _ => self.check_logical_operand_probe(operand),
        }
    }

    fn check_logical_operand_probe(&mut self, operand: &'hir Expr<'hir>) -> Result<PrimTy, ()> {
        let local_type = self.check_operand_local_type(operand)?;
        if let LocalType::Str = local_type {
            // `not s`/`s and x` — a `Str` operand in a `Bool` position
            // reports the `Bool` mismatch and recovers as `Bool`.
            self.errors.push(PrimitiveBodyError {
                node: operand.hir_id,
                kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                    expected: ScalarType::Primitive(PrimTy::Bool),
                    found: ScalarType::Str,
                },
            });
            return Ok(PrimTy::Bool);
        }
        if let LocalType::LiteralVariable(id) = local_type {
            // An integer or floating-point literal variable can
            // never resolve to `Bool`, so `not x` reports the
            // operand's family default rather than gating.
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if variable.resolved.is_none() {
                return Ok(literal_variable_default_type(variable.kind));
            }
        }
        self.concrete_local_type(local_type).ok_or(())
    }

    fn check_direct_call_logical(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
    ) -> Result<LocalType, ()> {
        if !matches!(operator, BinOp::And | BinOp::Or) {
            return Err(());
        }

        for operand in [left, right] {
            let operand_type = match operand.kind {
                ExprKind::Lit(Lit::Bool(_)) => {
                    self.record_expression_type(operand.hir_id, LocalType::Concrete(PrimTy::Bool));
                    PrimTy::Bool
                }
                // Unresolved literal variables fall back to their family
                // default like the initializer-position operands — the
                // operand-type check then reports the `Bool` mismatch.
                // Indexed and tuple-projection operands type through the
                // same probe: the element type comes out of the operand
                // walk exactly like a tail-position logical operand.
                ExprKind::Path(_)
                | ExprKind::Field { .. }
                | ExprKind::Index(..)
                | ExprKind::TupleField { .. } => self.check_logical_operand_probe(operand)?,
                _ => return Err(()),
            };
            self.check_logical_operand_type(operand, operand_type)?;
        }

        Ok(LocalType::Concrete(PrimTy::Bool))
    }

    /// `let s: Str = init` or `s = init` on a `Str` place: `Str` literals
    /// and `Str`-typed paths bind directly; a primitive initializer
    /// reports the `Str` mismatch; anything else stays outside the slice.
    fn check_str_annotated_initializer(&mut self, init: &Expr<'hir>) -> Result<LocalType, ()> {
        match init.kind {
            ExprKind::Lit(Lit::Str(_)) => {
                self.record_expression_type(init.hir_id, LocalType::Str);
                Ok(LocalType::Str)
            }
            ExprKind::FormatString(_) => {
                self.check_format_string(init)?;
                Ok(LocalType::Str)
            }
            // `let s: Str = self.text` — a `Str` field projection.
            ExprKind::Field { .. } => {
                match self
                    .input
                    .str_self_field_projections
                    .and_then(|fields| fields.get(&init.hir_id))
                    .copied()
                {
                    Some("`Str`") => {
                        self.record_expression_type(init.hir_id, LocalType::Str);
                        Ok(LocalType::Str)
                    }
                    _ => Err(()),
                }
            }
            // `let s: Str = { "a" }` or a statement-bearing block —
            // the statements check like body statements and the tail
            // must yield `Str`.
            ExprKind::Block(block) => {
                self.check_str_branch_block(block)?;
                self.record_expression_type(init.hir_id, LocalType::Str);
                Ok(LocalType::Str)
            }
            // `let s: Str = if c { "a" } else { "b" }` — the condition
            // checks like any `if` and each branch tail must yield `Str`.
            ExprKind::If { cond, then, els } => {
                self.check_if_condition(cond)?;
                self.check_str_branch_block(then)?;
                let Some(els) = els else {
                    return Err(());
                };
                self.check_str_branch_tail(els)?;
                self.record_expression_type(init.hir_id, LocalType::Str);
                Ok(LocalType::Str)
            }
            ExprKind::Match {
                scrutinee,
                arms,
                source,
            } => {
                self.check_match_tail(scrutinee, arms, source, LocalType::Str)?;
                self.record_expression_type(init.hir_id, LocalType::Str);
                Ok(LocalType::Str)
            }
            // `let s: Str = loop { break "a" }` — the loop seeds `β`
            // with `Str`, so each `break` value checks against it.
            ExprKind::Loop {
                body,
                label,
                source,
            } => {
                if source != LoopSource::Loop {
                    return Err(());
                }
                self.check_loop_value(init.hir_id, body, label, LoopBreakState::Str)?;
                self.record_expression_type(init.hir_id, LocalType::Str);
                Ok(LocalType::Str)
            }
            ExprKind::Lit(literal) => {
                self.errors.push(PrimitiveBodyError {
                    node: init.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                        expected: ScalarType::Str,
                        found: scalar_literal_kind(literal),
                    },
                });
                Ok(LocalType::Str)
            }
            // An indexed `Str` element validates its array base and index
            // through builtin indexing, then binds like any other `Str`
            // initializer.
            ExprKind::Index(base, index) => match self.check_builtin_index(base, index)? {
                found @ (LocalType::Str | LocalType::Error(_)) => Ok(found),
                LocalType::Concrete(found) => {
                    self.errors.push(PrimitiveBodyError {
                        node: init.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                    });
                    Ok(LocalType::Str)
                }
                LocalType::LiteralVariable(_) | LocalType::ErrorLiteralVariable(_) => Err(()),
                LocalType::Nominal(_) => Err(()),
                found @ LocalType::Composite(_) => {
                    let Some(tree) = self.composite_shape_tree(found) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: init.hir_id,
                        kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                            expected: ScalarType::Str,
                            found: tree,
                        },
                    });
                    Ok(LocalType::Str)
                }
            },
            // `let s: Str = make_str()` — a `-> Str` call's output
            // binds directly; a primitive output reports against
            // `Str` like a scalar path.
            ExprKind::Call { base: None, .. } => match self.check_direct_call(init)? {
                found @ (LocalType::Str | LocalType::Error(_)) => Ok(found),
                LocalType::Concrete(found) => {
                    self.errors.push(PrimitiveBodyError {
                        node: init.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                    });
                    Ok(LocalType::Str)
                }
                LocalType::LiteralVariable(_) | LocalType::ErrorLiteralVariable(_) => Err(()),
                LocalType::Nominal(_) => Err(()),
                found @ LocalType::Composite(_) => {
                    let Some(tree) = self.composite_shape_tree(found) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: init.hir_id,
                        kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                            expected: ScalarType::Str,
                            found: tree,
                        },
                    });
                    Ok(LocalType::Str)
                }
            },
            _ => match self.check_local_path(init)? {
                found @ LocalType::Composite(_) => {
                    let Some(tree) = self.composite_shape_tree(found) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: init.hir_id,
                        kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                            expected: ScalarType::Str,
                            found: tree,
                        },
                    });
                    Ok(LocalType::Str)
                }
                LocalType::Nominal(_) => return Err(()),
                LocalType::Str => Ok(LocalType::Str),
                LocalType::Concrete(found) => {
                    self.errors.push(PrimitiveBodyError {
                        node: init.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                    });
                    Ok(LocalType::Str)
                }
                LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                    let Some(variable) = self.literal_variables.get(id) else {
                        return Err(());
                    };
                    match variable.resolved {
                        Some(found) => self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                expected: ScalarType::Str,
                                found: ScalarType::Primitive(found),
                            },
                        }),
                        None => self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                expected: ScalarType::Str,
                                found: ScalarLiteralKind::Primitive(variable.kind),
                            },
                        }),
                    }
                    Ok(LocalType::Str)
                }
                LocalType::Error(_) => Ok(LocalType::Str),
            },
        }
    }

    /// Classify a non-`Str` comparison operand into the scalar type a
    /// `Str`-comparison mismatch names on its side: literals name their
    /// own type (`true` -> `Bool`, `1` -> the `I64` family default) and
    /// are still checked against it, so an out-of-range left literal
    /// reports `LiteralOutOfRange`; literal variables name their
    /// resolution or family default.
    fn scalar_operand_scalar_type(&mut self, operand: &'hir Expr<'hir>) -> Result<ScalarType, ()> {
        if let ExprKind::Lit(literal) = operand.kind {
            let Some(kind) = primitive_literal_kind(literal) else {
                return Err(());
            };
            let expected = match kind {
                PrimitiveLiteralKind::Integer => PrimTy::I64,
                PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
                PrimitiveLiteralKind::Bool => PrimTy::Bool,
                PrimitiveLiteralKind::Byte => PrimTy::Byte,
                PrimitiveLiteralKind::Character => PrimTy::Char,
            };
            self.check_annotated_literal(expected, literal, kind, operand.hir_id);
            return Ok(ScalarType::Primitive(expected));
        }
        match self.check_operand_local_type(operand)? {
            LocalType::Composite(_) | LocalType::Nominal(_) => return Err(()),
            LocalType::Concrete(found) => Ok(ScalarType::Primitive(found)),
            LocalType::Str => Ok(ScalarType::Str),
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let Some(variable) = self.literal_variables.get(id) else {
                    return Err(());
                };
                Ok(ScalarType::Primitive(variable.resolved.unwrap_or_else(
                    || literal_variable_default_type(variable.kind),
                )))
            }
            LocalType::Error(_) => Err(()),
        }
    }

    fn check_logical_operand_type(
        &mut self,
        operand: &'hir Expr<'hir>,
        operand_type: PrimTy,
    ) -> Result<(), ()> {
        match primitive_bool_operand_result(operand_type) {
            PrimitiveBoolOperandResult::Bool => {}
            PrimitiveBoolOperandResult::TypeMismatch { found } => {
                self.errors.push(PrimitiveBodyError {
                    node: operand.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: PrimTy::Bool,
                        found,
                    },
                });
            }
            PrimitiveBoolOperandResult::Unsupported => return Err(()),
        }
        Ok(())
    }

    fn concrete_local_type(&self, local_type: LocalType) -> Option<PrimTy> {
        let primitive = match local_type {
            LocalType::Concrete(primitive) => primitive,
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                self.literal_variables.get(id)?.resolved?
            }
            LocalType::Str
            | LocalType::Error(_)
            | LocalType::Composite(_)
            | LocalType::Nominal(_) => return None,
        };
        supports_primitive_literal(primitive).then_some(primitive)
    }

    fn check_annotated_literal(
        &mut self,
        expected: PrimTy,
        literal: Lit<'hir>,
        found: PrimitiveLiteralKind,
        node: HirId,
    ) {
        match check_primitive_literal(
            expected,
            literal,
            self.input.symbols,
            self.input.pointer_width,
        ) {
            PrimitiveLiteralResult::Match => {
                self.record_expression_type(node, LocalType::Concrete(expected));
            }
            PrimitiveLiteralResult::TypeMismatch => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::LiteralTypeMismatch { expected, found },
                });
            }
            PrimitiveLiteralResult::OutOfRange => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::LiteralOutOfRange { expected, found },
                });
            }
        }
    }

    fn local_type_for_unannotated_literal(
        &mut self,
        literal: Lit<'hir>,
        kind: PrimitiveLiteralKind,
        origin: HirId,
    ) -> LocalType {
        let local_type = match kind {
            PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint => {
                let id = self.literal_variables.len();
                self.literal_variables.push(LiteralVariable {
                    literal,
                    kind,
                    origin,
                    additional_site: None,
                    merged_with: None,
                    resolved: None,
                    pending_operator_traits: Vec::new(),
                    pending_neg_traits: Vec::new(),
                });
                LocalType::LiteralVariable(id)
            }
            PrimitiveLiteralKind::Bool => LocalType::Concrete(PrimTy::Bool),
            PrimitiveLiteralKind::Byte => LocalType::Concrete(PrimTy::Byte),
            PrimitiveLiteralKind::Character => LocalType::Concrete(PrimTy::Char),
        };
        self.record_expression_type(origin, local_type);
        local_type
    }

    fn check_annotated_path(
        &mut self,
        source_type: LocalType,
        expected: PrimTy,
        node: HirId,
    ) -> Result<(), ()> {
        match source_type {
            // A composite value never coerces to a primitive scalar —
            // a certain mismatch naming the composite type, not a
            // gate. Shapes whose leaves are not all concrete
            // primitives cannot render yet and stay gated.
            LocalType::Composite(_) => {
                let Some(tree) = self.composite_shape_tree(source_type) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: tree,
                    },
                });
            }
            // A nominal source never coerces to a primitive scalar —
            // the same certain mismatch, naming the nominal type.
            LocalType::Nominal(def) => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::NominalValueTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: def,
                    },
                });
            }
            LocalType::Concrete(found) if found != expected => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                });
            }
            LocalType::Concrete(_) => {}
            LocalType::Str => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: ScalarType::Str,
                    },
                });
            }
            LocalType::Error(_) => {}
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let Some((resolved, kind)) = self
                    .literal_variables
                    .get(id)
                    .map(|variable| (variable.resolved, variable.kind))
                else {
                    return Err(());
                };
                match resolved {
                    Some(found) if found != expected => {
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                        });
                    }
                    Some(_) => {}
                    None if literal_family_accepts(kind, expected) => {
                        self.resolve_literal_variable(id, expected)?;
                    }
                    None => {
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected,
                                found: kind,
                            },
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Check a call argument's computed type against the callee's
    /// parameter: `Primitive` parameters go through
    /// `check_annotated_path`; `Str` parameters take `Str` (and error)
    /// arguments and report like a `Str` annotation otherwise.
    fn check_call_parameter(
        &mut self,
        source_type: LocalType,
        expected: PrimitiveCallParameter,
        node: HirId,
    ) -> Result<(), ()> {
        match expected {
            PrimitiveCallParameter::Primitive(expected) => {
                return self.check_annotated_path(source_type, expected, node);
            }
            // A record parameter takes a same-record argument — copies,
            // parameters, and nested constructions all synthesize the
            // nominal type. Wrong-type arguments stay gated: primitive
            // diagnostics cannot name the record type.
            PrimitiveCallParameter::Record(def) => {
                return match source_type {
                    LocalType::Nominal(found) if found == def => Ok(()),
                    LocalType::Error(_) => Ok(()),
                    // Everything the kernel types exactly is a certain
                    // mismatch against a nominal expectation — a scalar,
                    // `Str`, a literal variable, or a different nominal
                    // type never coerces. Only composite arguments stay
                    // gated: their display is the composite type
                    // frontier.
                    LocalType::Nominal(found) => {
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                                expected: def,
                                found: NominalMismatchOperand::Nominal(found),
                            },
                        });
                        Ok(())
                    }
                    LocalType::Concrete(primitive) => {
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                                expected: def,
                                found: NominalMismatchOperand::Scalar(ScalarType::Primitive(
                                    primitive,
                                )),
                            },
                        });
                        Ok(())
                    }
                    LocalType::Str => {
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                                expected: def,
                                found: NominalMismatchOperand::Scalar(ScalarType::Str),
                            },
                        });
                        Ok(())
                    }
                    LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                        let Some(kind) = self.literal_variables.get(id).map(|v| v.kind) else {
                            return Err(());
                        };
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                                expected: def,
                                found: NominalMismatchOperand::Literal(kind),
                            },
                        });
                        Ok(())
                    }
                    LocalType::Composite(_) => Err(()),
                };
            }
            // A composite parameter takes a composite argument whose
            // leaves unify with the shape's — copies of composite
            // bindings pass leaf-wise exactly like composite annotated
            // initializers do. A scalar, `Str`, literal, or nominal
            // argument never coerces to the shape — a certain mismatch
            // naming the composite type, not a gate; the nominal
            // operand displays through the same def-name rendering the
            // other nominal diagnostics use.
            PrimitiveCallParameter::Composite(shape) => {
                let interned = intern_composite_shape(&shape, &mut self.composite_types);
                return match source_type {
                    LocalType::Composite(_) | LocalType::Error(_) => {
                        self.unify_composite_element(source_type, interned, node)
                    }
                    _ => {
                        let Some(operand) = self.composite_mismatch_operand(source_type) else {
                            return Err(());
                        };
                        self.errors.push(PrimitiveBodyError {
                            node,
                            kind: PrimitiveBodyErrorKind::CompositeTypeMismatch {
                                expected: shape,
                                found: operand,
                            },
                        });
                        Ok(())
                    }
                };
            }
            PrimitiveCallParameter::Str => {}
        }
        match source_type {
            LocalType::Str | LocalType::Error(_) => {}
            // A composite argument never coerces to `Str` — a certain
            // mismatch naming the composite type, not a gate. A nominal
            // argument never coerces either — it reports the declared
            // name through the same rendering nominal-at-scalar
            // positions use.
            LocalType::Nominal(def) => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::NominalValueTypeMismatch {
                        expected: ScalarType::Str,
                        found: def,
                    },
                });
            }
            found_type @ LocalType::Composite(_) => {
                let Some(tree) = self.composite_shape_tree(found_type) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                        expected: ScalarType::Str,
                        found: tree,
                    },
                });
            }
            LocalType::Concrete(found) => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Str,
                        found: ScalarType::Primitive(found),
                    },
                });
            }
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let Some((resolved, kind)) = self
                    .literal_variables
                    .get(id)
                    .map(|variable| (variable.resolved, variable.kind))
                else {
                    return Err(());
                };
                match resolved {
                    Some(found) => self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                    }),
                    None => self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarLiteralKind::Primitive(kind),
                        },
                    }),
                }
            }
        }
        Ok(())
    }

    /// Check a literal call argument against the callee's parameter:
    /// `Primitive` parameters go through `check_annotated_literal`;
    /// `Str` parameters take `Str` literals only.
    fn check_call_parameter_literal(
        &mut self,
        expected: PrimitiveCallParameter,
        literal: Lit<'hir>,
        node: HirId,
    ) -> Result<(), ()> {
        match expected {
            PrimitiveCallParameter::Primitive(expected) => {
                let Some(found) = primitive_literal_kind(literal) else {
                    return Ok(());
                };
                self.check_annotated_literal(expected, literal, found, node);
            }
            PrimitiveCallParameter::Str => {
                if matches!(literal, Lit::Str(_)) {
                    self.record_expression_type(node, LocalType::Str);
                } else {
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Str,
                            found: scalar_literal_kind(literal),
                        },
                    });
                }
            }
            // A literal never types as a record — the mismatch is
            // certain, so it diagnoses with the literal's kind.
            PrimitiveCallParameter::Record(def) => {
                let found = if matches!(literal, Lit::Str(_)) {
                    NominalMismatchOperand::Scalar(ScalarType::Str)
                } else {
                    let Some(kind) = primitive_literal_kind(literal) else {
                        return Err(());
                    };
                    NominalMismatchOperand::Literal(kind)
                };
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                        expected: def,
                        found,
                    },
                });
            }
            // A literal never types as a tuple or array — the mismatch
            // is certain, so it diagnoses with the literal's kind.
            PrimitiveCallParameter::Composite(shape) => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::CompositeTypeMismatch {
                        expected: shape,
                        found: CompositeMismatchOperand::Literal(scalar_literal_kind(literal)),
                    },
                });
            }
        }
        Ok(())
    }

    /// A unit-output signed call discards in statement and unit-tail
    /// positions: the arguments check against the signature exactly
    /// like a value-position call, but no result type is needed.
    /// Returns `Ok(false)` when the expression is not a unit-output
    /// call so the caller falls through to the general path.
    fn check_unit_output_call(&mut self, expression: &Expr<'hir>) -> Result<bool, ()> {
        let ExprKind::Call {
            callee,
            args,
            base: None,
        } = expression.kind
        else {
            return Ok(false);
        };
        let Some(signature) = self
            .input
            .call_signatures
            .and_then(|signatures| signatures.get(&expression.hir_id))
            .filter(|signature| signature.callee == callee.hir_id)
            .filter(|signature| signature.output == PrimitiveCallOutput::Unit)
            .cloned()
        else {
            return Ok(false);
        };
        self.check_signature_call_args(expression, args, &signature)?;
        Ok(true)
    }

    fn check_expr_stmt(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        // Statement-position `if`/`match` expressions discard their result;
        // branches and arms admit only statement blocks so the discarded
        // value is `()` (§6.11.1). Bare `block` statements stay gated.
        match expression.kind {
            ExprKind::If { cond, then, els } => return self.check_if_stmt(cond, then, els),
            ExprKind::Match {
                scrutinee,
                arms,
                source,
            } => return self.check_match_stmt(scrutinee, arms, source),
            ExprKind::Loop {
                body,
                label,
                source,
            } => return self.check_loop_stmt(expression.hir_id, body, label, source),
            ExprKind::Break { label, value } => {
                return self.check_break(expression.hir_id, label, value);
            }
            ExprKind::Continue { label } => return self.check_continue(expression.hir_id, label),
            ExprKind::Return(value) => return self.check_return(expression.hir_id, value),
            ExprKind::Block(_) => return Err(()),
            _ => {}
        }
        // A unit-output call in statement position checks its arguments
        // against the signature and discards the result — the unit value
        // needs no representation (spec 6.11.1). Value positions keep
        // gating until unit types exist in the kernel.
        if self.check_unit_output_call(expression)? {
            return Ok(());
        }
        // Expression statements discard their value wherever the enclosing
        // function returns (spec 6.11.1/6.25.2): they synthesize without
        // an expectation — the return type never constrains them.
        let local_type = self
            .check_initializer_value(expression, None)
            .map(|check| check.local_type)?;
        self.record_expression_type(expression.hir_id, local_type);
        Ok(())
    }

    /// A statement-only block: every admitted statement, no tail expression.
    /// A value tail would be a discarded non-`()` value — out of scope.
    fn check_stmt_block(&mut self, block: &'hir Block<'hir>) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        let literal_floor = self.literal_variables.len();
        for stmt in block.stmts {
            self.check_stmt(stmt)?;
        }
        // A `break`/`continue` tail (including the `while` desugaring's
        // `else { break }` block) is a statement-shaped exit; other value
        // tails would discard a non-`()` value — out of scope.
        match block.tail {
            None => {}
            Some(tail) => match tail.kind {
                ExprKind::Break { label, value } => self.check_break(tail.hir_id, label, value)?,
                ExprKind::Continue { label } => self.check_continue(tail.hir_id, label)?,
                // An `if`/`match` tail in statement position discards its
                // result like an `if`/`match` statement — the `while`
                // desugaring's then-block ends with the user's `if`.
                ExprKind::If { .. } | ExprKind::Match { .. } => self.check_expr_stmt(tail)?,
                ExprKind::Return(value) => self.check_return(tail.hir_id, value)?,
                _ => return Err(()),
            },
        }
        self.default_unresolved_literals(literal_floor);
        Ok(())
    }

    /// Statement-position `loop`/`while` (`for` desugars to iterator calls
    /// and `Option` matches that stay gated inside its body). The loop
    /// pushes a `Γ.loops` entry so `break`/`continue` inside it resolve.
    fn check_loop_stmt(
        &mut self,
        hir_id: HirId,
        body: &'hir Block<'hir>,
        label: Option<Label>,
        source: LoopSource,
    ) -> Result<(), ()> {
        self.check_loop_core(hir_id, body, label, source, LoopBreakState::Unfixed)?;
        Ok(())
    }

    /// A `loop` in value position: `β` starts at the caller's seed — the
    /// expected type when one is known (tail / annotated initializer) or
    /// `Unfixed` for a fresh `β` (unannotated initializer). Returns the
    /// frame's break state so the caller can bind `τ = β`.
    fn check_loop_value(
        &mut self,
        hir_id: HirId,
        body: &'hir Block<'hir>,
        label: Option<Label>,
        seed: LoopBreakState,
    ) -> Result<LoopBreakState, ()> {
        self.check_loop_core(hir_id, body, label, LoopSource::Loop, seed)
    }

    /// Shared body checking for statement- and value-position loops: the
    /// label-shadow diagnostic, the frame's lifetime across the body's
    /// statements and tail, and the body's literal defaulting once the
    /// frame is popped.
    fn check_loop_core(
        &mut self,
        hir_id: HirId,
        body: &'hir Block<'hir>,
        label: Option<Label>,
        source: LoopSource,
        break_state: LoopBreakState,
    ) -> Result<LoopBreakState, ()> {
        if body.safety != Safety::Safe {
            return Err(());
        }
        // §6.16.4: a label that repeats an enclosing label in the same
        // body is LABEL_SHADOWED — the inner frame still shadows for
        // resolution.
        if let Some(label) = label {
            if self
                .loop_stack
                .iter()
                .any(|frame| frame.label == Some(label.name))
            {
                self.errors.push(PrimitiveBodyError {
                    node: hir_id,
                    kind: PrimitiveBodyErrorKind::LabelShadowed,
                });
            }
        }
        self.loop_stack.push(LoopFrame {
            label: label.map(|label| label.name),
            source,
            break_state,
        });
        let literal_floor = self.literal_variables.len();
        let result = (|| {
            for stmt in body.stmts {
                self.check_stmt(stmt)?;
            }
            // The `while` desugaring ends the body with a synthetic `if`
            // tail; user `loop` bodies admit break/continue tails only —
            // a value tail would make the block non-`()`.
            match body.tail {
                None => Ok(()),
                Some(tail) => match tail.kind {
                    ExprKind::Break { label, value } => self.check_break(tail.hir_id, label, value),
                    ExprKind::Continue { label } => self.check_continue(tail.hir_id, label),
                    // The loop body checks against `()` (T-Loop), so an
                    // `if`/`match` tail discards branch-wise like any
                    // other unit-position tail — this is what admits the
                    // `while` desugaring's user body.
                    ExprKind::If { .. } | ExprKind::Match { .. } => {
                        self.check_unit_tail_expression(tail)
                    }
                    ExprKind::Return(value) => self.check_return(tail.hir_id, value),
                    _ => Err(()),
                },
            }
        })();
        // Default the body's literals while the frame is still on the
        // stack: the loop's own `β` is then excluded like any enclosing
        // loop's, so a `break` value's literal outlives the loop and
        // resolves against downstream constraints — `let x = loop {
        // break 5 }` infers `x` from its uses exactly like an if-join
        // initializer does (spec 6.16.1: `τ = β`). An unconstrained `β`
        // still defaults at the enclosing scope's floor with the same
        // type it would have received here.
        if result.is_ok() {
            self.default_unresolved_literals(literal_floor);
        }
        let frame = self.loop_stack.pop();
        result?;
        Ok(frame
            .map(|frame| frame.break_state)
            .unwrap_or(LoopBreakState::Unfixed))
    }

    /// `break` targets the innermost loop, or the innermost loop carrying
    /// `label` (§6.16.4). A value is only valid on `loop` — `while`/`for`
    /// report `INVALID_BREAK_VALUE`; `loop` values stay gated until the
    /// loop's result type is inferred.
    fn check_break(
        &mut self,
        hir_id: HirId,
        label: Option<Label>,
        value: Option<&'hir Expr<'hir>>,
    ) -> Result<(), ()> {
        let target = match label {
            Some(label) => self
                .loop_stack
                .iter()
                .rposition(|frame| frame.label == Some(label.name)),
            None => self.loop_stack.len().checked_sub(1),
        };
        let Some(index) = target else {
            self.errors.push(PrimitiveBodyError {
                node: hir_id,
                kind: if label.is_some() {
                    PrimitiveBodyErrorKind::UndeclaredLabel
                } else {
                    PrimitiveBodyErrorKind::BreakOutsideLoop
                },
            });
            return Ok(());
        };
        if let Some(value) = value {
            if self.loop_stack[index].source != LoopSource::Loop {
                self.errors.push(PrimitiveBodyError {
                    node: value.hir_id,
                    kind: PrimitiveBodyErrorKind::InvalidBreakValue,
                });
                return Ok(());
            }
            match self.loop_stack[index].break_state {
                // `β` was already unified with `()` by a bare `break`.
                LoopBreakState::Bare => self.errors.push(PrimitiveBodyError {
                    node: value.hir_id,
                    kind: PrimitiveBodyErrorKind::InvalidBreakValue,
                }),
                LoopBreakState::Unfixed => {
                    let local_type = self.check_break_value(value)?;
                    self.record_break_value_type(index, value, local_type)?;
                }
                LoopBreakState::Concrete(expected) => {
                    self.check_expr_expected(value, expected)?;
                }
                // `β` is composite: the value checks against the shape
                // leaf-wise like a composite return value — matching
                // composites pass, leaf mismatches and scalar values
                // diagnose through the shared composite machinery.
                LoopBreakState::Composite(composite) => {
                    self.check_composite_expr_expected(value, LocalType::Composite(composite))?;
                }
                // `β` is `Str`: the value validates like a `Str`
                // branch tail (mismatches report, unknowns gate).
                LoopBreakState::Str => {
                    self.check_str_branch_tail(value)?;
                }
                LoopBreakState::LiteralVariable(id) => {
                    // `β`'s group may have resolved through another
                    // constraint site between breaks — behave as if `β`
                    // were concrete from the start.
                    if let Some(found) = self.literal_variable_group_type(id) {
                        self.loop_stack[index].break_state = LoopBreakState::Concrete(found);
                        self.check_expr_expected(value, found)?;
                        return Ok(());
                    }
                    let local_type = self.check_break_value(value)?;
                    self.record_break_value_type(index, value, local_type)?;
                }
            }
            return Ok(());
        }
        // A bare `break` unifies `β` with `()` — mixing it with a valued
        // break reports `INVALID_BREAK_VALUE` since `()` is not a `PrimTy`.
        match self.loop_stack[index].break_state {
            LoopBreakState::Unfixed => {
                self.loop_stack[index].break_state = LoopBreakState::Bare;
            }
            LoopBreakState::Bare => {}
            LoopBreakState::Concrete(_)
            | LoopBreakState::Composite(_)
            | LoopBreakState::LiteralVariable(_)
            | LoopBreakState::Str => {
                self.errors.push(PrimitiveBodyError {
                    node: hir_id,
                    kind: PrimitiveBodyErrorKind::InvalidBreakValue,
                });
            }
        }
        Ok(())
    }

    /// Records a checked `break` value against the frame's `β`. The
    /// state is re-read rather than assumed to match the one the `break`
    /// entered with: checking `value` can itself resolve `β` when the
    /// value is a nested `loop` containing a labeled `break` into this
    /// very frame (`break 'l loop { break 'l true, break 1 }`).
    fn record_break_value_type(
        &mut self,
        index: usize,
        value: &'hir Expr<'hir>,
        local_type: LocalType,
    ) -> Result<(), ()> {
        // A `LiteralVariable` value or state whose group already resolved
        // behaves like the concrete type it resolved to — the same
        // resolved-carry rule the `Unfixed` arm applies. Without this, a
        // group resolved mid-evaluation (e.g. a labeled `break 'l m`
        // merging `β` into an already-resolved group) would hit
        // `resolve_literal_variable`'s re-resolution refusal and gate a
        // sound program.
        let local_type = match local_type {
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                match self.literal_variable_group_type(id) {
                    Some(found) => LocalType::Concrete(found),
                    None => local_type,
                }
            }
            other => other,
        };
        if let LoopBreakState::LiteralVariable(id) = self.loop_stack[index].break_state
            && let Some(found) = self.literal_variable_group_type(id)
        {
            self.loop_stack[index].break_state = LoopBreakState::Concrete(found);
        }
        match self.loop_stack[index].break_state {
            LoopBreakState::Unfixed => {
                self.loop_stack[index].break_state = match local_type {
                    LocalType::Nominal(_) => return Err(()),
                    // A composite break value fixes `β` to the interned
                    // shape — later breaks check leaf-wise.
                    LocalType::Composite(composite) => LoopBreakState::Composite(composite),
                    LocalType::Concrete(found) => LoopBreakState::Concrete(found),
                    LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                        // A break value may carry an already-resolved
                        // literal variable (`break 1 + n` where `n` has
                        // a concrete type) — `β` is fixed, not fresh.
                        match self.literal_variable_group_type(id) {
                            Some(found) => LoopBreakState::Concrete(found),
                            None => LoopBreakState::LiteralVariable(id),
                        }
                    }
                    LocalType::Error(_) => LoopBreakState::Unfixed,
                    // A `Str` break value fixes `β` to `Str`.
                    LocalType::Str => LoopBreakState::Str,
                };
            }
            // A bare `break` inside `value` unified `β` with `()` — this
            // valued `break` can no longer apply.
            LoopBreakState::Bare => self.errors.push(PrimitiveBodyError {
                node: value.hir_id,
                kind: PrimitiveBodyErrorKind::InvalidBreakValue,
            }),
            // The state can only re-read as composite when the value
            // itself contained a nested `loop` whose labeled `break`
            // fixed `β` mid-check — an exotic shape whose sound
            // re-check needs the value re-walked; gate it with the
            // nominal floor.
            LoopBreakState::Composite(_) => return Err(()),
            LoopBreakState::Concrete(expected) => match local_type {
                // A composite value can never fit a scalar `β` — a
                // certain mismatch naming both sides, mirroring the
                // scalar return tail rule.
                LocalType::Composite(composite) => {
                    let Some(tree) = self.composite_shape_tree(LocalType::Composite(composite))
                    else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: value.hir_id,
                        kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                            expected: ScalarType::Primitive(expected),
                            found: tree,
                        },
                    });
                }
                LocalType::Nominal(_) => return Err(()),
                LocalType::Concrete(found) => {
                    if found != expected {
                        self.errors.push(PrimitiveBodyError {
                            node: value.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                        });
                    }
                }
                LocalType::Str => {
                    self.errors.push(PrimitiveBodyError {
                        node: value.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Primitive(expected),
                            found: ScalarType::Str,
                        },
                    });
                }
                LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                    match self.literal_variable_group_type(id) {
                        Some(found) => {
                            if found != expected {
                                self.errors.push(PrimitiveBodyError {
                                    node: value.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                                });
                            }
                        }
                        None => {
                            let Some(kind) =
                                self.literal_variables.get(id).map(|variable| variable.kind)
                            else {
                                return Err(());
                            };
                            if literal_family_accepts(kind, expected) {
                                self.resolve_literal_variable(id, expected)?;
                            } else {
                                self.errors.push(PrimitiveBodyError {
                                    node: value.hir_id,
                                    kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                        expected: literal_variable_default_type(kind),
                                        found: concrete_literal_family(expected),
                                    },
                                });
                            }
                        }
                    }
                }
                LocalType::Error(_) => {}
            },
            // `β` is `Str`: `Str` break values keep the state, an
            // error type stays inert, and anything else reports the
            // `Str` mismatch.
            LoopBreakState::Str => match local_type {
                LocalType::Composite(_) | LocalType::Nominal(_) => return Err(()),
                LocalType::Str | LocalType::Error(_) => {}
                LocalType::Concrete(found) => {
                    self.errors.push(PrimitiveBodyError {
                        node: value.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                    });
                }
                LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                    let Some(variable) = self.literal_variables.get(id) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: value.hir_id,
                        kind: match variable.resolved {
                            Some(found) => PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                expected: ScalarType::Str,
                                found: ScalarType::Primitive(found),
                            },
                            None => PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                expected: ScalarType::Str,
                                found: ScalarLiteralKind::Primitive(variable.kind),
                            },
                        },
                    });
                }
            },
            LoopBreakState::LiteralVariable(id) => match local_type {
                // A concrete break value fixes `β` — later literal
                // breaks keep flowing through it.
                LocalType::Concrete(found) => {
                    let Some(kind) = self.literal_variables.get(id).map(|variable| variable.kind)
                    else {
                        return Err(());
                    };
                    if literal_family_accepts(kind, found) {
                        self.resolve_literal_variable(id, found)?;
                        self.loop_stack[index].break_state = LoopBreakState::Concrete(found);
                    } else {
                        // `break 1` then `break true`: the value
                        // cannot join `β`'s literal family — the
                        // diagnostic names `β`'s default.
                        self.errors.push(PrimitiveBodyError {
                            node: value.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected: literal_variable_default_type(kind),
                                found: concrete_literal_family(found),
                            },
                        });
                    }
                }
                // Another literal break value joins `β`'s group so
                // all of them resolve to the same eventual type.
                LocalType::LiteralVariable(other) => {
                    let (Some(kind), Some(other_kind)) = (
                        self.literal_variables.get(id).map(|variable| variable.kind),
                        self.literal_variables
                            .get(other)
                            .map(|variable| variable.kind),
                    ) else {
                        return Err(());
                    };
                    if self.literal_variable_group_root(id)
                        == self.literal_variable_group_root(other)
                    {
                        // The same variable (or merge group) breaks
                        // twice — `β` and the value already share a
                        // group, nothing to join.
                    } else if kind == other_kind {
                        self.merge_literal_variables(id, other)?;
                    } else {
                        self.errors.push(PrimitiveBodyError {
                            node: value.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected: literal_variable_default_type(kind),
                                found: other_kind,
                            },
                        });
                    }
                }
                // `break "a"` under a literal `β` names `β`'s default
                // type against `Str`.
                LocalType::Str => {
                    let Some(kind) = self.literal_variables.get(id).map(|variable| variable.kind)
                    else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: value.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Primitive(literal_variable_default_type(kind)),
                            found: ScalarType::Str,
                        },
                    });
                }
                _ => return Err(()),
            },
        }
        Ok(())
    }

    /// A `break` value while the loop's `β` is still unfixed: value shapes
    /// that need a known expected type (`if`/`match`/`return` tails and
    /// `~literal`) stay gated; everything else flows through
    /// `check_expr_value`, where `expected` is unused by the admitted
    /// shapes (the function's return type is passed as an inert stand-in).
    fn check_break_value(&mut self, value: &'hir Expr<'hir>) -> Result<LocalType, ()> {
        // `Str`-shaped break values join `β` as `Str` — the whole
        // expression validates like a `Str` branch tail.
        if self.str_shaped_initializer(value) {
            self.check_str_branch_tail(value)?;
            return Ok(LocalType::Str);
        }
        match value.kind {
            // `if`/`match` break values join `β`'s literal group through
            // the same literal-join path unannotated `let` initializers
            // use — branches must still be literal tails.
            ExprKind::If { cond, then, els } => {
                return self.check_literal_join_if(cond, then, els);
            }
            ExprKind::Match {
                scrutinee,
                arms,
                source,
            } => {
                return self.check_literal_join_match(scrutinee, arms, source);
            }
            // A `loop` `break` value yields its own `τ` — the inner `β`
            // resolved or left as a literal group binds to the outer `β`
            // like an unannotated `let` initializer binds it.
            ExprKind::Loop {
                body,
                label,
                source,
            } => {
                if source != LoopSource::Loop {
                    return Err(());
                }
                return match self.check_loop_value(
                    value.hir_id,
                    body,
                    label,
                    LoopBreakState::Unfixed,
                )? {
                    LoopBreakState::Concrete(found) => Ok(LocalType::Concrete(found)),
                    LoopBreakState::Composite(composite) => Ok(LocalType::Composite(composite)),
                    LoopBreakState::LiteralVariable(id) => {
                        match self.literal_variable_group_type(id) {
                            Some(found) => Ok(LocalType::Concrete(found)),
                            None => Ok(LocalType::LiteralVariable(id)),
                        }
                    }
                    LoopBreakState::Str => Ok(LocalType::Str),
                    LoopBreakState::Unfixed | LoopBreakState::Bare => Err(()),
                };
            }
            ExprKind::Return(..) => {
                return Err(());
            }
            ExprKind::Unary(UnOp::BitNot, operand) if matches!(operand.kind, ExprKind::Lit(_)) => {
                return Err(());
            }
            _ => {}
        }
        // Composite break values synthesize without the function
        // return type: tuple/array literals build their shape
        // element-wise exactly like unannotated `let` initializers,
        // so `let t = loop { break (1, 2) }` infers the composite
        // binding. Scalar values keep the return-type path — their
        // literal joining depends on it.
        if matches!(value.kind, ExprKind::Tuple(_) | ExprKind::Array(_)) {
            return self
                .check_initializer_value(value, None)
                .map(|check| check.local_type);
        }
        let Some(return_type) = self.input.return_type else {
            return Err(());
        };
        self.check_expr_value(value, return_type)
    }

    /// `continue` resolves like `break`, minus the value rule.
    /// `return e` checks `e` against the declared primitive return type like a
    /// tail; a bare `return` in a non-unit body reports TYPE_MISMATCH (§6.17).
    fn check_return(&mut self, hir_id: HirId, value: Option<&'hir Expr<'hir>>) -> Result<(), ()> {
        if let Some(composite) = self.composite_return_type {
            // A composite `return` value checks against the return shape
            // like a composite tail; a bare `return` is unit-typed — a
            // certain mismatch mirroring the primitive missing-return
            // diagnostic.
            return match value {
                Some(value) => self.check_composite_expr_expected(value, composite),
                None => {
                    let Some(tree) = self.composite_shape_tree(composite) else {
                        return Err(());
                    };
                    self.errors.push(PrimitiveBodyError {
                        node: hir_id,
                        kind: PrimitiveBodyErrorKind::MissingCompositeReturnValue {
                            expected: tree,
                        },
                    });
                    Ok(())
                }
            };
        }
        // `return N(v: 0)` in a record-returning body checks the
        // value through the shared nominal tail walk — constructors,
        // calls, projections, copies, and structural forms admit
        // exactly like a block tail does.
        if let Some(nominal_def) = self.input.nominal_return_def {
            return match value {
                Some(value) => self.check_nominal_tail_expr(value, nominal_def),
                None => Err(()),
            };
        }
        let Some(return_type) = self.input.return_type else {
            return Err(());
        };
        match value {
            Some(value) => self.check_expr_expected(value, return_type),
            None => {
                self.errors.push(PrimitiveBodyError {
                    node: hir_id,
                    kind: PrimitiveBodyErrorKind::MissingReturnValue {
                        expected: return_type,
                    },
                });
                Ok(())
            }
        }
    }

    fn check_continue(&mut self, hir_id: HirId, label: Option<Label>) -> Result<(), ()> {
        let found = match label {
            Some(label) => self
                .loop_stack
                .iter()
                .any(|frame| frame.label == Some(label.name)),
            None => !self.loop_stack.is_empty(),
        };
        if !found {
            self.errors.push(PrimitiveBodyError {
                node: hir_id,
                kind: if label.is_some() {
                    PrimitiveBodyErrorKind::UndeclaredLabel
                } else {
                    PrimitiveBodyErrorKind::ContinueOutsideLoop
                },
            });
        }
        Ok(())
    }

    /// Statement-position `if`/`else if`/`else`: branches are statement-only
    /// blocks, so the expression is `()` and an `else` is optional.
    fn check_if_stmt(
        &mut self,
        condition: &'hir Expr<'hir>,
        then: &'hir Block<'hir>,
        els: Option<&'hir Expr<'hir>>,
    ) -> Result<(), ()> {
        self.check_if_condition(condition)?;
        match els {
            // An `if` without `else` has type `()` and its block checks
            // against `()` (spec 6.14.1), so a tail value discards per
            // §6.25.2 — independent of the `if`'s own position.
            None => self.check_block_unit(then),
            Some(els) => {
                // The statement-position `if` synthesizes: the first
                // branch determines the type every other branch checks
                // against. Only statement-shaped first branches are in
                // scope — they are `()`-typed, so the rest of the chain
                // checks branch-wise against `()` exactly like a unit
                // tail. Value-carrying first branches need cross-branch
                // unification and stay gated.
                self.check_stmt_block(then)?;
                if matches!(
                    then.tail.map(|tail| tail.kind),
                    Some(ExprKind::Return(..) | ExprKind::Break { .. } | ExprKind::Continue { .. })
                ) {
                    // A first branch ending in `return`/`break`/`continue`
                    // diverges, so its type is `Never` rather than `()` —
                    // the rest of the chain synthesizes on its own (spec
                    // 6.14.1 rule 2). Plain `else` blocks need no
                    // unification, so they check against `()` like any
                    // unit block; `else if` chains and branching `else`
                    // tails do, and stay gated.
                    return match els.kind {
                        ExprKind::Block(block) if !block_branches_on_value_tail(block) => {
                            self.check_block_unit(block)
                        }
                        _ => Err(()),
                    };
                }
                self.check_unit_if_else_tail(els)
            }
        }
    }

    // Primitive `match` scrutinees are direct scalar literals, plain
    // local/const paths, member consts, or record-field leaves whose
    // primitive type the driver projected. Other receiver projections stay
    // outside this slice.
    fn check_primitive_match_scrutinee(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
    ) -> Result<PrimTy, ()> {
        // `match 1 { 0 => .., _ => .. }` — once a non-binding pattern
        // needs the scrutinee head, an integer literal defaults to `I64`
        // immediately (spec 5.16.4). Bool/byte/char literals already know
        // their type. When every pattern is a binding or wildcard, no
        // pattern forces that default point; numeric scrutinees then need
        // end-of-body literal inference this flat representation cannot
        // carry, so they stay gated rather than misdiagnosing a downstream
        // constraint as `I64`. Float literal scrutinees are outside the
        // slice for the same reason — and float patterns are not valid
        // patterns at all.
        if let ExprKind::Lit(literal) = scrutinee.kind {
            let Some(kind) = primitive_literal_kind(literal) else {
                return Err(());
            };
            let head_required = arms.iter().any(|arm| {
                !matches!(
                    arm.pat.kind,
                    PatKind::Wild | PatKind::Binding { sub: None, .. }
                )
            });
            let scrutinee_type = match kind {
                PrimitiveLiteralKind::Integer if head_required => PrimTy::I64,
                PrimitiveLiteralKind::Bool => PrimTy::Bool,
                PrimitiveLiteralKind::Byte => PrimTy::Byte,
                PrimitiveLiteralKind::Character => PrimTy::Char,
                _ => return Err(()),
            };
            self.check_annotated_literal(scrutinee_type, literal, kind, scrutinee.hir_id);
            return Ok(scrutinee_type);
        }
        // Operator expressions synthesize through the operand funnel like
        // `if` conditions (spec 6.27): `match x > 5 { .. }` types the
        // comparison and drives pattern checking with `Bool`. Tuple
        // field projections and built-in indexing synthesize through the
        // same funnel — `match t.0 { .. }` drives pattern checking with
        // the projected leaf type; composite-yielding projections stay
        // gated below (`concrete_local_type` has no composite display).
        if matches!(
            scrutinee.kind,
            ExprKind::Binary(..)
                | ExprKind::Unary(..)
                | ExprKind::TupleField { .. }
                | ExprKind::Index(..)
        ) {
            let local_type = self.check_operand_local_type(scrutinee)?;
            // A resolved literal variable is concrete for pattern
            // checking: `match 1 + x` at `x: I32` resolves the addition
            // to `I32` even though the operand funnel keeps the variable
            // wrapper on the literal-left arithmetic path.
            let Some(scrutinee_type) = self.concrete_local_type(local_type) else {
                return Err(());
            };
            return Ok(scrutinee_type);
        }
        if let ExprKind::Field { .. } = scrutinee.kind
            && let Some(primitive) = self
                .input
                .self_field_projections
                .and_then(|fields| fields.get(&scrutinee.hir_id))
        {
            self.record_expression_type(scrutinee.hir_id, LocalType::Concrete(*primitive));
            return Ok(*primitive);
        }
        if !matches!(scrutinee.kind, ExprKind::Path(_))
            && self.const_path_local_type(scrutinee).is_none()
        {
            return Err(());
        }
        let local_type = self.check_local_path(scrutinee)?;
        // A resolved literal-variable binding is concrete for pattern
        // checking (`match x` after `take(x)` fixed the variable's
        // type); a still-unresolved one stays gated — defaulting it
        // here would fire before downstream constraints (the reverted
        // first iteration mis-diagnosed `match x { _ => x }` in an
        // `-> I32` body exactly that way).
        let Some(scrutinee_type) = self.concrete_local_type(local_type) else {
            return Err(());
        };
        Ok(scrutinee_type)
    }

    /// Statement-position `match`: the same scrutinee, pattern, guard and
    /// exhaustiveness admission as `check_match_tail`, but arm bodies must
    /// be statement-only blocks.
    /// Range-for desugar recognition: `for item in start..end { body }`
    /// lowers to the iterator protocol with fully synthetic nodes, so
    /// the shape is unambiguous — an outer `ForLoop` match whose
    /// scrutinee calls the synthetic `IntoIterator::into_iter` lang
    /// path on a range literal shape. Rather than typing the protocol
    /// machinery (which is trait resolution proper), the checker
    /// verifies the range bounds are integer-typed, binds the loop
    /// pattern to that integer type, and checks the user body as unit.
    /// Anything outside the exact desugar shape — non-range iterables,
    /// open ranges, non-integer bounds — keeps gating through `Err`.
    fn check_range_for_loop(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
    ) -> Result<(), ()> {
        let ExprKind::Call {
            callee,
            args,
            base: None,
        } = scrutinee.kind
        else {
            return Err(());
        };
        let ExprKind::Path(callee_path) = callee.kind else {
            return Err(());
        };
        if callee_path.root != PathRoot::Lang(LangItem::IntoIteratorIntoIter)
            || !callee_path.segments.is_empty()
            || args.len() != 1
            || args[0].name.is_some()
        {
            return Err(());
        }
        let item_type = if let ExprKind::Range {
            start: Some(start),
            end: Some(end),
            ..
        } = args[0].expr.kind
        {
            let range_type = {
                let start_check = self.check_initializer_value(start, None)?;
                let end_check = self.check_initializer_value(end, None)?;
                let classify = |this: &Self, local_type: LocalType| -> Result<Option<PrimTy>, ()> {
                    match local_type {
                        LocalType::Concrete(primitive) if is_integer_primitive(primitive) => {
                            Ok(Some(primitive))
                        }
                        LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                            let variable = this.literal_variables.get(id).ok_or(())?;
                            if let Some(resolved) = variable.resolved {
                                if is_integer_primitive(resolved) {
                                    return Ok(Some(resolved));
                                }
                                return Err(());
                            }
                            if !is_integer_primitive(literal_variable_default_type(variable.kind)) {
                                return Err(());
                            }
                            Ok(None)
                        }
                        _ => Err(()),
                    }
                };
                let start_class = classify(self, start_check.local_type)?;
                let end_class = classify(self, end_check.local_type)?;
                match (
                    start_class,
                    end_class,
                    start_check.local_type,
                    end_check.local_type,
                ) {
                    (Some(start_ty), Some(end_ty), _, _) if start_ty == end_ty => start_ty,
                    (Some(start_ty), None, _, LocalType::LiteralVariable(id))
                    | (Some(start_ty), None, _, LocalType::ErrorLiteralVariable(id)) => {
                        self.resolve_literal_variable(id, start_ty)?;
                        start_ty
                    }
                    (None, Some(end_ty), LocalType::LiteralVariable(id), _)
                    | (None, Some(end_ty), LocalType::ErrorLiteralVariable(id), _) => {
                        self.resolve_literal_variable(id, end_ty)?;
                        end_ty
                    }
                    (None, None, _, _) => PrimTy::I64,
                    _ => return Err(()),
                }
            };
            LocalType::Concrete(range_type)
        } else {
            let iterable_check = self.check_initializer_value(args[0].expr, None)?;
            let LocalType::Composite(composite) = iterable_check.local_type else {
                return Err(());
            };
            let Some(CompositeType::Array { elem, .. }) = self.composite_types.get(composite)
            else {
                return Err(());
            };
            *elem
        };
        // The single outer arm binds the hidden `%iter` — machinery —
        // and its body is the `ForLoop`-sourced loop whose tail matches
        // `Iterator.next` on it. The first arm of that match is the
        // user loop: `Some(binding)` wraps the loop pattern and its
        // body is the user body.
        let [outer_arm] = arms else { return Err(()) };
        let ExprKind::Loop {
            body: loop_body,
            label: loop_label,
            source: LoopSource::ForLoop,
            ..
        } = outer_arm.body.kind
        else {
            return Err(());
        };
        let Some(next_match) = loop_body.tail else {
            return Err(());
        };
        let ExprKind::Match {
            scrutinee: next_scrutinee,
            arms: next_arms,
            source: MatchSource::ForLoop,
        } = next_match.kind
        else {
            return Err(());
        };
        let ExprKind::Call {
            callee: next_callee,
            ..
        } = next_scrutinee.kind
        else {
            return Err(());
        };
        let ExprKind::Path(next_path) = next_callee.kind else {
            return Err(());
        };
        if next_path.root != PathRoot::Lang(LangItem::IteratorNext) {
            return Err(());
        }
        let [some_arm, _none_arm] = next_arms else {
            return Err(());
        };
        let PatKind::Ctor {
            path: some_path,
            args: Some(some_args),
            has_rest: false,
        } = some_arm.pat.kind
        else {
            return Err(());
        };
        if some_path.root != PathRoot::Lang(LangItem::OptionSome) || some_args.len() != 1 {
            return Err(());
        }
        match some_args[0].pat.kind {
            PatKind::Binding {
                binding: item_binding,
                mode,
                sub: None,
                ..
            } => {
                self.known_bindings.insert(item_binding, item_type);
                if mode == BindingMode::Var {
                    self.mutable_bindings.insert(item_binding);
                }
            }
            PatKind::Wild => {}
            _ => return Err(()),
        }
        let ExprKind::Block(user_body) = some_arm.body.kind else {
            return Err(());
        };
        // The desugared `loop` never reaches `check_loop_core` — this
        // checker validates the desugar shape piecemeal — so the user
        // body must run with the loop frame explicitly on the stack:
        // `break`/`continue` inside a `for` body target it exactly like
        // they target a `while` desugar's frame (§6.16.4), a valued
        // `break` reports `INVALID_BREAK_VALUE` through the same
        // `ForLoop` source check, and a repeated label shadows like any
        // other loop's.
        if let Some(label) = loop_label {
            if self
                .loop_stack
                .iter()
                .any(|frame| frame.label == Some(label.name))
            {
                self.errors.push(PrimitiveBodyError {
                    node: some_arm.body.hir_id,
                    kind: PrimitiveBodyErrorKind::LabelShadowed,
                });
            }
        }
        self.loop_stack.push(LoopFrame {
            label: loop_label.map(|label| label.name),
            source: LoopSource::ForLoop,
            break_state: LoopBreakState::Unfixed,
        });
        let result = self.check_block_unit(user_body);
        self.loop_stack.pop();
        result
    }

    fn check_match_stmt(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        source: MatchSource,
    ) -> Result<(), ()> {
        if source == MatchSource::ForLoop {
            return self.check_range_for_loop(scrutinee, arms);
        }
        // `if let`/`while let` desugar to spec-equivalent matches
        // (spec 6.14.2): the arm and scrutinee checking is
        // source-agnostic, so all three sources admit alike.
        if !matches!(
            source,
            MatchSource::Normal | MatchSource::IfLet | MatchSource::WhileLet
        ) {
            return Err(());
        }
        if let Some(enum_def) = self.enum_scrutinee_def(scrutinee) {
            return self
                .check_enum_match_arms(scrutinee, arms, enum_def, EnumMatchMode::Unit)
                .map(|_| ());
        }
        if matches!(scrutinee.kind, ExprKind::Call { .. }) {
            if let Ok(LocalType::Str) = self.check_direct_call(scrutinee) {
                return self.check_str_match_arms(scrutinee, arms);
            }
        } else if matches!(scrutinee.kind, ExprKind::Path(_))
            && self
                .resolve_local_path(scrutinee)
                .is_ok_and(|local_type| matches!(local_type, LocalType::Str))
        {
            return self.check_str_match_arms(scrutinee, arms);
        }
        // `match (a, b)` — an inline tuple construction — synthesizes
        // the composite scrutinee type element-wise exactly like an
        // unannotated `let` initializer does, so the destructuring
        // arms check against the same shapes a bound copy drives.
        if matches!(scrutinee.kind, ExprKind::Tuple(_)) {
            if let Ok(check) = self.check_initializer_value(scrutinee, None) {
                if let LocalType::Composite(composite) = check.local_type {
                    return self.check_tuple_match_arms(
                        scrutinee,
                        arms,
                        composite,
                        EnumMatchMode::Unit,
                    );
                }
            }
        }
        if matches!(scrutinee.kind, ExprKind::Path(_))
            && let Ok(LocalType::Composite(composite)) = self.check_local_path(scrutinee)
        {
            return self.check_tuple_match_arms(scrutinee, arms, composite, EnumMatchMode::Unit);
        }
        let scrutinee_type = if matches!(scrutinee.kind, ExprKind::Call { .. }) {
            // A signed direct call scrutinee types through the call
            // walk: nominal outputs take the enum arm checking,
            // primitive outputs drive the pattern checking below.
            match self.check_direct_call(scrutinee) {
                Ok(LocalType::Nominal(enum_def)) => {
                    return self
                        .check_enum_match_arms(scrutinee, arms, enum_def, EnumMatchMode::Unit)
                        .map(|_| ());
                }
                Ok(LocalType::Concrete(primitive)) => primitive,
                _ => return Err(()),
            }
        } else {
            self.check_primitive_match_scrutinee(scrutinee, arms)?
        };
        let mut catch_all = false;
        let mut bool_cover = (false, false);
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        for arm in arms {
            let check_body = |this: &mut Self| -> Result<(), ()> {
                let ExprKind::Block(block) = arm.body.kind else {
                    // A bare arm body in statement position checks against
                    // `()`: statement position is unit-expected (spec
                    // 6.25.1), so every arm body checks against it
                    // directly (spec 6.15.1 rule 1) and any resulting
                    // value discards per 6.25.2 — no cross-arm
                    // unification is needed here.
                    return this.check_unit_tail_expression(arm.body);
                };
                this.check_stmt_block(block)
            };
            // A synthesized `_` arm — the `if let`/`while let` desugar's
            // fallback — is never diagnosed: an irrefutable user pattern
            // would otherwise report on code the user did not write
            // (spec 6.14.2 warns on the condition pattern instead, a
            // separate slice).
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                if let PatKind::Binding {
                    mode: BindingMode::Value,
                    binding,
                    sub: None,
                    ..
                } = arm.pat.kind
                {
                    arm_binding = Some((
                        binding,
                        self.known_bindings
                            .insert(binding, LocalType::Concrete(scrutinee_type)),
                    ));
                }
                // Guards still type-check even though the arm can never
                // match — spec 6.22 checks every arm.
                let guard_result = arm
                    .guard
                    .map(|guard| self.check_if_condition(guard))
                    .unwrap_or(Ok(()));
                let body_result = check_body(self);
                self.restore_arm_binding(&mut arm_binding);
                guard_result?;
                body_result?;
                continue;
            }
            self.check_match_arm_pattern(
                arm,
                scrutinee_type,
                &mut catch_all,
                &mut bool_cover,
                &mut arm_binding,
            )?;
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| check_body(self));
            self.restore_arm_binding(&mut arm_binding);
            body_result?;
        }
        if !catch_all
            && !(scrutinee_type == PrimTy::Bool && bool_cover == (true, true))
            && !integer_patterns_cover_domain(arms, scrutinee_type)
        {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(())
    }

    /// `expected` is the type the expression's value unifies with: the
    /// return type at tail positions, or the annotation at annotated
    /// initializer/assign positions.
    // Tail-position unary operand admission mirrors the driver:
    // `-`/`~` over paths or self fields (`-lit` never reaches here — the
    // parser folds it into a literal), `~` over integer/byte literals,
    // and `not` over the logical-operand shapes `check_logical_operand`
    // handles. The runtime checkers gate anything this admission covers
    // that stays unsupported, so the predicate only needs to be a
    // superset of the driver mirror.
    /// `match` over a `Str` scrutinee (spec 6.21.3, N-C-33): string
    /// literal patterns byte-compare; all other literal kinds mismatch.
    /// Strings are never exhaustive, so a catch-all arm is required —
    /// its absence reports `NonExhaustiveMatch` exactly like primitive
    /// scrutinees that are not fully covered.
    fn check_str_match_arms(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
    ) -> Result<(), ()> {
        let mut catch_all = false;
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        for arm in arms {
            let check_body = |this: &mut Self| -> Result<(), ()> {
                let ExprKind::Block(block) = arm.body.kind else {
                    return this.check_unit_tail_expression(arm.body);
                };
                this.check_stmt_block(block)
            };
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                let mut scratch_catch_all = false;
                self.check_str_arm_pattern(arm, &mut scratch_catch_all, &mut arm_binding)?;
            } else {
                self.check_str_arm_pattern(arm, &mut catch_all, &mut arm_binding)?;
            }
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| check_body(self));
            self.restore_arm_binding(&mut arm_binding);
            body_result?;
        }
        if !catch_all {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(())
    }

    /// Unannotated `let x = match s { "a" => 1, _ => 2 }` over a `Str`
    /// scrutinee: the patterns check through the shared str-arm walk,
    /// the arm bodies join as literal sites like the primitive join.
    fn check_str_literal_join_match(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
    ) -> Result<LocalType, ()> {
        let mut catch_all = false;
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        let mut joined = None;
        for arm in arms {
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                let mut scratch_catch_all = false;
                let pattern_check =
                    self.check_str_arm_pattern(arm, &mut scratch_catch_all, &mut arm_binding);
                // Valid-but-unsupported shapes (a wildcard or binding inside
                // an or-pattern, …) must not hard-fail a function over an
                // arm that never executes — the warning stands alone.
                // Shapes that can never match a `Str` scrutinee stay gated
                // the same as in reachable position.
                if pattern_check.is_err()
                    && matches!(
                        arm.pat.kind,
                        PatKind::Ctor { args: Some(_), .. }
                            | PatKind::ImplicitMember { .. }
                            | PatKind::Tuple(_)
                    )
                {
                    pattern_check?;
                }
            } else {
                self.check_str_arm_pattern(arm, &mut catch_all, &mut arm_binding)?;
            }
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| self.join_literal_arm_site(arm.body, &mut joined));
            self.restore_arm_binding(&mut arm_binding);
            body_result?;
        }
        if !catch_all {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(joined.unwrap_or(LocalType::Error(None)))
    }

    /// A unit-constructor-shaped pattern in a `Str` match is a const
    /// reference: valid when the const is `Str`-typed, a mismatch when
    /// primitive. Float consts are never valid patterns.
    fn check_str_const_pattern(
        &mut self,
        pattern_node: HirId,
        diagnostic_node: HirId,
    ) -> Result<(), ()> {
        let Some(const_type) = self
            .input
            .const_path_types
            .and_then(|types| types.get(&pattern_node))
        else {
            return Err(());
        };
        match const_type {
            ConstPathType::Str => Ok(()),
            ConstPathType::Primitive(primitive) => {
                // Float consts are never valid patterns — the spec-mandated
                // diagnostic is `CONST_PATTERN_TYPE`, not a mismatch.
                let kind = if matches!(primitive, PrimTy::F32 | PrimTy::F64) {
                    PrimitiveBodyErrorKind::ConstPatternType {
                        found: ScalarType::Primitive(*primitive),
                    }
                } else {
                    PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Str,
                        found: ScalarType::Primitive(*primitive),
                    }
                };
                self.errors.push(PrimitiveBodyError {
                    node: diagnostic_node,
                    kind,
                });
                Ok(())
            }
        }
    }

    fn check_str_arm_pattern(
        &mut self,
        arm: &'hir Arm<'hir>,
        catch_all: &mut bool,
        arm_binding: &mut Option<(BindingId, Option<LocalType>)>,
    ) -> Result<(), ()> {
        match arm.pat.kind {
            PatKind::Lit(literal) => {
                self.check_str_literal_pattern(literal, arm.pat.hir_id);
            }
            PatKind::Ctor {
                args: None,
                has_rest: false,
                path,
                ..
            } => {
                self.check_str_const_pattern(path.hir_id, arm.pat.hir_id)?;
            }
            PatKind::Or(alternatives)
                if !alternatives.is_empty()
                    && alternatives.iter().all(|alternative| {
                        matches!(alternative.kind, PatKind::Lit(_))
                            || matches!(
                                alternative.kind,
                                PatKind::Ctor {
                                    args: None,
                                    has_rest: false,
                                    ..
                                }
                            )
                    }) =>
            {
                for alternative in alternatives {
                    match alternative.kind {
                        PatKind::Lit(literal) => {
                            self.check_str_literal_pattern(literal, alternative.hir_id);
                        }
                        PatKind::Ctor { path, .. } => {
                            self.check_str_const_pattern(path.hir_id, alternative.hir_id)?;
                        }
                        _ => return Err(()),
                    }
                }
            }
            PatKind::Wild => *catch_all = arm.guard.is_none(),
            PatKind::Binding {
                mode: BindingMode::Value,
                binding,
                sub: None,
                ..
            } => {
                *catch_all = arm.guard.is_none();
                *arm_binding = Some((binding, self.known_bindings.insert(binding, LocalType::Str)));
            }
            PatKind::Binding {
                mode: BindingMode::Value,
                binding,
                sub: Some(sub),
                ..
            } => {
                *arm_binding = Some((binding, self.known_bindings.insert(binding, LocalType::Str)));
                match sub.kind {
                    PatKind::Wild => *catch_all = arm.guard.is_none(),
                    PatKind::Lit(literal) => {
                        self.check_str_literal_pattern(literal, sub.hir_id);
                    }
                    PatKind::Ctor {
                        args: None,
                        has_rest: false,
                        path,
                        ..
                    } => {
                        self.check_str_const_pattern(path.hir_id, sub.hir_id)?;
                    }
                    PatKind::Or(alternatives)
                        if !alternatives.is_empty()
                            && alternatives.iter().all(|alternative| {
                                matches!(alternative.kind, PatKind::Lit(_))
                                    || matches!(
                                        alternative.kind,
                                        PatKind::Ctor {
                                            args: None,
                                            has_rest: false,
                                            ..
                                        }
                                    )
                            }) =>
                    {
                        for alternative in alternatives {
                            match alternative.kind {
                                PatKind::Lit(literal) => {
                                    self.check_str_literal_pattern(literal, alternative.hir_id);
                                }
                                PatKind::Ctor { path, .. } => {
                                    self.check_str_const_pattern(path.hir_id, alternative.hir_id)?;
                                }
                                _ => return Err(()),
                            }
                        }
                    }
                    _ => return Err(()),
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }

    fn check_str_literal_pattern(&mut self, literal: Lit<'hir>, node: HirId) {
        if matches!(literal, Lit::Str(_)) {
            return;
        }
        self.errors.push(PrimitiveBodyError {
            node,
            kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                expected: ScalarType::Str,
                found: scalar_literal_kind(literal),
            },
        });
    }

    fn unary_tail_operand_is_admissible(&self, operator: UnOp, operand: &Expr<'hir>) -> bool {
        match (operator, operand.kind) {
            (_, ExprKind::Path(_)) => true,
            (_, ExprKind::Field { .. }) => self.self_field_leaf_is_admissible(operand),
            // `-xs[0]`/`~t.0` — a projection operand of the arithmetic
            // unary operators types its element through the shared
            // operand probe in the unary fast path, so the shape
            // admission is shape-only here exactly like the logical
            // mirror's projection leaves.
            (UnOp::Neg | UnOp::BitNot, ExprKind::Index(..) | ExprKind::TupleField { .. }) => true,
            (UnOp::BitNot, ExprKind::Lit(literal)) => matches!(
                primitive_literal_kind(literal),
                Some(PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::Byte)
            ),
            (UnOp::Not, _) => self.logical_operand_shape_is_admissible(operand),
            _ => false,
        }
    }

    fn self_field_leaf_is_admissible(&self, operand: &Expr<'hir>) -> bool {
        self.input
            .self_field_projections
            .is_some_and(|fields| fields.contains_key(&operand.hir_id))
            || self
                .input
                .str_self_field_projections
                .is_some_and(|fields| fields.contains_key(&operand.hir_id))
            || self
                .input
                .unknown_self_fields
                .is_some_and(|fields| fields.contains(&operand.hir_id))
    }

    // Every leaf and tree shape `check_logical_operand` can type or
    // diagnose — the driver's `primitive_logical_init_operand_shape`
    // mirror refuses anything narrower, and refusal is what publishes
    // Unsupported, so admitting a superset here is consistent.
    fn logical_operand_shape_is_admissible(&self, operand: &Expr<'hir>) -> bool {
        match operand.kind {
            // Indexed and tuple-projection operands type through the
            // shared operand probe exactly like paths do — the probe
            // either types the element or the body gates, so the shape
            // admission is shape-only here just like the driver's.
            ExprKind::Index(..)
            | ExprKind::TupleField { .. }
            | ExprKind::Lit(_)
            | ExprKind::Path(_)
            | ExprKind::Block(_)
            | ExprKind::If { .. }
            | ExprKind::Match { .. } => true,
            ExprKind::Field { .. } => self.self_field_leaf_is_admissible(operand),
            ExprKind::Call { base: None, .. } => self
                .input
                .call_signatures
                .is_some_and(|signatures| signatures.contains_key(&operand.hir_id)),
            ExprKind::Unary(UnOp::Not, inner) => self.logical_operand_shape_is_admissible(inner),
            ExprKind::Binary(operator, left, right) => match operator {
                BinOp::And | BinOp::Or => {
                    self.logical_operand_shape_is_admissible(left)
                        && self.logical_operand_shape_is_admissible(right)
                }
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                    self.operand_shape_is_admissible(left)
                        && self.operand_shape_is_admissible(right)
                }
                _ => false,
            },
            _ => false,
        }
    }

    // The comparison-leaf counterpart of
    // `logical_operand_shape_is_admissible`: the driver mirror's nested
    // operand shapes — literals, paths, fields, direct calls, the
    // initializer unary shapes, nested binary trees, and blocks.
    fn operand_shape_is_admissible(&self, operand: &Expr<'hir>) -> bool {
        match operand.kind {
            // Indexed and tuple-projection operands type through the
            // same probe the tail positions already use — `xs[0] + 1`
            // and `t.0 == 1` check as tails — so their nested shapes
            // admit here exactly like paths.
            ExprKind::Index(..)
            | ExprKind::TupleField { .. }
            | ExprKind::Lit(_)
            | ExprKind::Path(_)
            | ExprKind::Block(_)
            | ExprKind::If { .. }
            | ExprKind::Match { .. } => true,
            ExprKind::Field { .. } => self.self_field_leaf_is_admissible(operand),
            ExprKind::Call { base: None, .. } => self
                .input
                .call_signatures
                .is_some_and(|signatures| signatures.contains_key(&operand.hir_id)),
            ExprKind::Unary(UnOp::Not, inner) => self.logical_operand_shape_is_admissible(inner),
            ExprKind::Unary(UnOp::Neg, inner) => {
                matches!(inner.kind, ExprKind::Path(_))
                    || (matches!(inner.kind, ExprKind::Field { .. })
                        && self.self_field_leaf_is_admissible(inner))
            }
            ExprKind::Unary(UnOp::BitNot, inner) => match inner.kind {
                ExprKind::Path(_) => true,
                ExprKind::Field { .. } => self.self_field_leaf_is_admissible(inner),
                ExprKind::Lit(literal) => matches!(
                    primitive_literal_kind(literal),
                    Some(PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::Byte)
                ),
                _ => false,
            },
            ExprKind::Binary(_, left, right) => {
                self.operand_shape_is_admissible(left) && self.operand_shape_is_admissible(right)
            }
            _ => false,
        }
    }

    fn check_expr_value(
        &mut self,
        expression: &Expr<'hir>,
        expected: PrimTy,
    ) -> Result<LocalType, ()> {
        let local_type = if self.expression_has_unknown_field_error(expression) {
            // The shared tainted path recovers every root shape
            // `check_error_tainted_expression` supports — leaf roots
            // (`self.missing`), unary roots (`-self.missing`), and binary
            // trees (`self.missing + 1`) — so tails follow the
            // statement-position recovery.
            self.check_error_tainted_expression(expression)?;
            if let Some(id) = self.error_tainted_literal_variable(expression) {
                LocalType::ErrorLiteralVariable(id)
            } else {
                LocalType::Error(self.known_error_tainted_result_type(expression))
            }
        } else {
            match expression.kind {
                ExprKind::Call { .. } => self.check_direct_call(expression)?,
                ExprKind::Field { .. } => {
                    if let Some(local_type) = self.const_path_local_type(expression) {
                        local_type
                    } else if let Some(primitive) = self
                        .input
                        .self_field_projections
                        .and_then(|fields| fields.get(&expression.hir_id))
                    {
                        LocalType::Concrete(*primitive)
                    } else if let Some(def) = self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&expression.hir_id))
                    {
                        // `Color.Red` — a unit variant construction
                        // types as its enum's nominal identity.
                        LocalType::Nominal(*def)
                    } else {
                        match self
                            .input
                            .str_self_field_projections
                            .and_then(|fields| fields.get(&expression.hir_id))
                            .copied()
                        {
                            Some("`Str`") => LocalType::Str,
                            _ => return Err(()),
                        }
                    }
                }
                ExprKind::Block(block) => {
                    self.check_block_expected(block, expected)?;
                    LocalType::Concrete(expected)
                }
                ExprKind::Unary(UnOp::Not, operand) => {
                    // `not e` admits the same operand-position logical
                    // shapes as `let x = not e` (path, `Bool` literal,
                    // `not`, `and`/`or`, comparison).
                    let operand_type = self.check_logical_operand(operand)?;
                    self.check_logical_operand_type(operand, operand_type)?;
                    LocalType::Concrete(PrimTy::Bool)
                }
                ExprKind::Unary(UnOp::BitNot, operand)
                    if matches!(operand.kind, ExprKind::Lit(_)) =>
                {
                    // Literal `~` operands follow the let-initializer
                    // shapes: integer literals take the expected type,
                    // byte literals are `Byte`.
                    let ExprKind::Lit(literal) = operand.kind else {
                        return Err(());
                    };
                    match primitive_literal_kind(literal) {
                        Some(PrimitiveLiteralKind::Integer) => {
                            self.check_annotated_literal(
                                expected,
                                literal,
                                PrimitiveLiteralKind::Integer,
                                operand.hir_id,
                            );
                            LocalType::Concrete(expected)
                        }
                        Some(PrimitiveLiteralKind::Byte) => {
                            self.record_expression_type(
                                operand.hir_id,
                                LocalType::Concrete(PrimTy::Byte),
                            );
                            if expected != PrimTy::Byte {
                                self.errors.push(PrimitiveBodyError {
                                    node: expression.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                                        expected,
                                        found: PrimTy::Byte,
                                    },
                                });
                            }
                            LocalType::Concrete(expected)
                        }
                        _ => return Err(()),
                    }
                }
                ExprKind::Unary(operator, operand)
                    if matches!(operator, UnOp::Neg | UnOp::BitNot)
                        && matches!(
                            operand.kind,
                            ExprKind::Path(_)
                                | ExprKind::Field { .. }
                                | ExprKind::Index(..)
                                | ExprKind::TupleField { .. }
                        ) =>
                {
                    match (operator, operand.kind) {
                        (UnOp::Neg, ExprKind::Path(_))
                        | (UnOp::Neg, ExprKind::Index(..) | ExprKind::TupleField { .. }) => {
                            self.check_direct_call_neg_path(operand, expression.hir_id)?
                        }
                        (_, ExprKind::Path(_))
                        | (_, ExprKind::Index(..) | ExprKind::TupleField { .. }) => {
                            self.check_bitwise_not_path(operand, expression.hir_id)?
                        }
                        // `-self.f`/`~self.f` in tail position evaluate the
                        // field operand's declared type — same desugar as
                        // the unary field operands elsewhere.
                        _ => self.check_direct_call_unary_field(
                            operand,
                            operator,
                            expression.hir_id,
                        )?,
                    }
                }
                // Binary tails share the local-initializer family checkers:
                // the tail expression's result is unified with the return
                // type the way the initializer's is unified with the
                // annotation.
                ExprKind::Binary(operator, left, right) => {
                    if matches!(
                        operator,
                        BinOp::Add
                            | BinOp::Sub
                            | BinOp::Mul
                            | BinOp::Div
                            | BinOp::Rem
                            | BinOp::WrapAdd
                            | BinOp::WrapSub
                            | BinOp::WrapMul
                    ) {
                        self.check_arithmetic(operator, left, right, expression.hir_id)?
                    } else if matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor) {
                        self.check_bitwise(operator, left, right, expression.hir_id)?
                    } else if matches!(operator, BinOp::Shl | BinOp::Shr) {
                        self.check_shift(operator, left, right, expression.hir_id, true)?
                    } else if matches!(operator, BinOp::And | BinOp::Or) {
                        self.check_logical(operator, left, right)?
                    } else {
                        self.check_comparison(operator, left, right)?
                    }
                }
                ExprKind::Lit(Lit::Str(_)) => {
                    self.record_expression_type(expression.hir_id, LocalType::Str);
                    LocalType::Str
                }
                ExprKind::Lit(literal) => {
                    let Some(kind) = primitive_literal_kind(literal) else {
                        return Err(());
                    };
                    self.local_type_for_unannotated_literal(literal, kind, expression.hir_id)
                }
                // `if` tails reuse `check_block` for each branch so the
                // branch tails unify with the return type the way the
                // outer tail does. Branches with statements stay outside
                // this slice, mirroring the driver admission.
                ExprKind::If { cond, then, els } => {
                    self.check_if_tail(cond, then, els, expected)?
                }
                ExprKind::Match {
                    scrutinee,
                    arms,
                    source,
                } => {
                    self.check_match_tail(scrutinee, arms, source, LocalType::Concrete(expected))?
                }
                // A `return` in tail position is the never-typed exit
                // expression: the value is checked against the
                // function's return type (not the surrounding expected
                // type — an annotated `let x: Bool = if flag { return true }
                // else { false }` in an I32 body still checks `true`
                // against I32), and a bare `return` reports the same
                // missing-value diagnostic as the statement form.
                ExprKind::Return(value) => {
                    self.check_return(expression.hir_id, value)?;
                    LocalType::Concrete(expected)
                }
                // A `loop` tail yields the type `break` values fix through
                // `β` — here `β` is the expected type, so each `break v`
                // checks `v ⇐ expected` directly (§6.16.1: `β = X` when the
                // loop has a known expected type). A bare-only loop unifies
                // `β` with `()` and reports INVALID_BREAK_VALUE — `PrimTy`
                // has no `()` member to name in a TypeMismatch.
                ExprKind::Loop {
                    body,
                    label,
                    source,
                } => {
                    if source != LoopSource::Loop {
                        return Err(());
                    }
                    self.check_loop_value(
                        expression.hir_id,
                        body,
                        label,
                        LoopBreakState::Concrete(expected),
                    )?;
                    LocalType::Concrete(expected)
                }
                // Tuple field projections and built-in indexing read
                // composite locals — the scalar result unifies with the
                // expectation like a path tail.
                ExprKind::TupleField { base, index } => {
                    self.check_tuple_field_projection(base, index, expression.hir_id)?
                }
                ExprKind::Index(base, index) => self.check_builtin_index(base, index)?,
                _ => {
                    // A keyed bare `None` types as its enum's nominal
                    // identity in every value position — the primitive
                    // expectation then diagnoses the mismatch exactly
                    // like the qualified field spelling does.
                    if let Some(def) = self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&expression.hir_id))
                        .copied()
                    {
                        LocalType::Nominal(def)
                    } else {
                        self.check_local_path(expression)?
                    }
                }
            }
        };
        Ok(local_type)
    }

    fn check_expr_expected(&mut self, expression: &Expr<'hir>, expected: PrimTy) -> Result<(), ()> {
        self.validate_projection_bases_in(expression)?;
        let local_type = self.check_expr_value(expression, expected)?;
        match local_type {
            // A composite value never coerces to a primitive scalar — a
            // certain mismatch naming the composite type, not a gate.
            // Shapes whose leaves are not all concrete primitives cannot
            // render yet and stay gated.
            LocalType::Composite(_) => {
                let Some(tree) = self.composite_shape_tree(local_type) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: tree,
                    },
                });
            }
            // A nominal value never coerces to a primitive scalar —
            // the same certain mismatch, naming the nominal type.
            LocalType::Nominal(def) => {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalValueTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: def,
                    },
                });
            }
            LocalType::Error(found) => {
                if let Some(found) = found {
                    self.check_concrete_tail_type(found, expected, expression.hir_id);
                }
            }
            LocalType::Str => {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: ScalarType::Str,
                    },
                });
            }
            LocalType::Concrete(found) => {
                self.check_concrete_tail_type(found, expected, expression.hir_id);
            }
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let Some((resolved, kind)) = self
                    .literal_variables
                    .get(id)
                    .map(|variable| (variable.resolved, variable.kind))
                else {
                    return Err(());
                };
                match resolved {
                    Some(found) => {
                        self.check_concrete_tail_type(found, expected, expression.hir_id)
                    }
                    None if literal_family_accepts(kind, expected) => {
                        self.resolve_literal_variable(id, expected)?;
                    }
                    None => {
                        self.errors.push(PrimitiveBodyError {
                            node: expression.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                expected,
                                found: kind,
                            },
                        });
                    }
                }
            }
        }
        self.record_expression_type(expression.hir_id, local_type);
        Ok(())
    }

    /// Validates an assignment place: a plain path to a preceding local whose
    /// type is already concrete. Field/tuple/index/dereference places stay
    /// gated (`Err`), a non-place target pushes `INVALID_ASSIGN_TARGET` and
    /// returns `Ok(None)`, and an immutable target pushes `ASSIGN_TO_IMMUTABLE`
    /// while still returning the place so the right side is checked too.
    /// Mutability of a projection place (`t.0`, `a[i]`) is the
    /// mutability of its root local binding — `var t` permits `t.0 = e`,
    /// an immutable `let t` diagnoses at the assignment.
    fn check_projection_place_mutability(&mut self, lhs: &Expr<'hir>) {
        let mut base = lhs;
        loop {
            match base.kind {
                ExprKind::TupleField { base: inner, .. }
                | ExprKind::Index(inner, _)
                | ExprKind::Field { base: inner, .. } => {
                    base = inner;
                }
                _ => break,
            }
        }
        let ExprKind::Path(_) = base.kind else {
            return;
        };
        let Some(binding) = self.plain_local_path_binding(base) else {
            return;
        };
        if self.known_bindings.contains_key(&binding) && !self.mutable_bindings.contains(&binding) {
            self.errors.push(PrimitiveBodyError {
                node: lhs.hir_id,
                kind: PrimitiveBodyErrorKind::AssignToImmutable,
            });
        }
    }

    fn assign_place(&mut self, lhs: &'hir Expr<'hir>) -> Result<Option<(LocalType,)>, ()> {
        let ExprKind::Path(_) = lhs.kind else {
            return match lhs.kind {
                // Tuple-field and index places resolve the leaf type
                // through the same projection logic reads use; the
                // mutability requirement applies to the root binding.
                ExprKind::TupleField { base, index } => {
                    let leaf = self.check_tuple_field_projection(base, index, lhs.hir_id)?;
                    self.check_projection_place_mutability(lhs);
                    Ok(Some((leaf,)))
                }
                ExprKind::Index(base, index) => {
                    let leaf = self.check_builtin_index(base, index)?;
                    self.check_projection_place_mutability(lhs);
                    Ok(Some((leaf,)))
                }
                // A record field place resolves its leaf type through
                // the same projection map reads use — record parameters
                // and constructed bindings project primitive fields.
                // Enum-typed fields key the nominal projection map
                // instead: the place takes the nominal identity, so the
                // assignment checks the right side through the shared
                // nominal walk exactly like a scalar place does.
                ExprKind::Field { .. } => {
                    if let Some(primitive) = self
                        .input
                        .self_field_projections
                        .and_then(|fields| fields.get(&lhs.hir_id))
                        .copied()
                    {
                        self.check_projection_place_mutability(lhs);
                        return Ok(Some((LocalType::Concrete(primitive),)));
                    }
                    let Some(def) = self
                        .input
                        .nominal_field_projections
                        .and_then(|fields| fields.get(&lhs.hir_id))
                        .copied()
                    else {
                        return Err(());
                    };
                    self.check_projection_place_mutability(lhs);
                    Ok(Some((LocalType::Nominal(def),)))
                }
                ExprKind::Unary(UnOp::Deref, _) => Err(()),
                _ => {
                    self.errors.push(PrimitiveBodyError {
                        node: lhs.hir_id,
                        kind: PrimitiveBodyErrorKind::InvalidAssignTarget,
                    });
                    Ok(None)
                }
            };
        };
        let Some(binding) = self.plain_local_path_binding(lhs) else {
            return Err(());
        };
        let Some(local_type) = self.known_bindings.get(&binding).copied() else {
            return Err(());
        };
        if !matches!(
            local_type,
            LocalType::Concrete(_)
                | LocalType::Str
                | LocalType::LiteralVariable(_)
                | LocalType::Error(_)
                | LocalType::ErrorLiteralVariable(_)
                | LocalType::Composite(_)
                | LocalType::Nominal(_)
        ) {
            return Err(());
        }
        if !self.mutable_bindings.contains(&binding) {
            self.errors.push(PrimitiveBodyError {
                node: lhs.hir_id,
                kind: PrimitiveBodyErrorKind::AssignToImmutable,
            });
        }
        Ok(Some((local_type,)))
    }

    /// Simple assignment `place = e`. A concrete place checks `e` at the
    /// coercion site to the place type. An unannotated literal `var` place
    /// (`var x = 1; x = 2`) keeps the binding's shared literal variable: a
    /// literal right side joins it as an additional literal site, and a
    /// concretely typed right side resolves the variable at the assignment.
    fn check_assign_stmt(
        &mut self,
        lhs: &'hir Expr<'hir>,
        rhs: &'hir Expr<'hir>,
    ) -> Result<(), ()> {
        let Some((place_type,)) = self.assign_place(lhs)? else {
            return Ok(());
        };
        match place_type {
            LocalType::Concrete(place_type) => {
                self.check_initializer_value(rhs, Some(place_type))?;
                self.record_expression_type(lhs.hir_id, LocalType::Concrete(place_type));
                Ok(())
            }
            // An error-typed place (a recovered destructured binding, say)
            // already carries its own diagnostic — the right side checks
            // for its own errors and the assignment itself is accepted. An
            // annotated binding still assigns at its annotation: `var n:
            // U64 = self.missing` range-checks later values at `U64`.
            LocalType::Error(_) | LocalType::ErrorLiteralVariable(_) => {
                let binding = self.plain_local_path_binding(lhs);
                let annotation = binding
                    .and_then(|binding| self.binding_annotation_types.get(&binding).copied());
                self.check_initializer_value(rhs, annotation)?;
                Ok(())
            }
            // `s = e` on a `Str` place desugars like `let s: Str = e` — the
            // right side is checked against `Str` at the coercion site.
            LocalType::Str => {
                self.check_str_annotated_initializer(rhs)?;
                self.record_expression_type(lhs.hir_id, LocalType::Str);
                Ok(())
            }
            // `n = n.bump()` — a nominal place checks the right side
            // against the record type like a nominal branch tail:
            // constructors, signature calls, projections, copies, and
            // structural `if`/`match`/block forms all admit through
            // the shared nominal walk. A mismatched right side gates
            // conservatively rather than diagnosing, matching the
            // branch-tail error floor.
            LocalType::Nominal(def) => {
                self.check_nominal_tail_expr(rhs, def)?;
                self.record_expression_type(lhs.hir_id, LocalType::Nominal(def));
                Ok(())
            }
            LocalType::LiteralVariable(id) => {
                if let ExprKind::Lit(literal) = rhs.kind {
                    let Some(variable) = self.literal_variables.get(id) else {
                        return Err(());
                    };
                    // A variable already resolved by an earlier constraint
                    // checks the literal against the resolved type directly —
                    // `var x = 1` used at `U8` range-checks a later `x = 300`
                    // at `U8` instead of joining the literal group.
                    if let Some(expected) = variable.resolved {
                        match primitive_literal_kind(literal) {
                            Some(found) => {
                                self.check_annotated_literal(expected, literal, found, rhs.hir_id);
                            }
                            // A `Str`/`Slice<Byte>` literal never unifies with
                            // the integer/floating-point family (spec 6.3).
                            None => {
                                self.errors.push(PrimitiveBodyError {
                                    node: rhs.hir_id,
                                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                        expected: ScalarType::Primitive(expected),
                                        found: scalar_literal_kind(literal),
                                    },
                                });
                            }
                        }
                        self.record_expression_type(rhs.hir_id, LocalType::Concrete(expected));
                        return Ok(());
                    }
                    let literal_kind = primitive_literal_kind(literal);
                    if literal_kind != Some(variable.kind) {
                        // A literal of another family can never unify with
                        // the variable's family (spec 6.3: integer literals
                        // unify only with integer types, float literals only
                        // with `F32`/`F64`), so the assignment mismatches no
                        // matter which type the variable later resolves to.
                        // The expected side names the family default — the
                        // type the variable takes when nothing else constrains
                        // it — like the comparison-operand recovery does.
                        self.errors.push(PrimitiveBodyError {
                            node: rhs.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                expected: ScalarType::Primitive(literal_variable_default_type(
                                    variable.kind,
                                )),
                                found: scalar_literal_kind(literal),
                            },
                        });
                        self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
                        return Ok(());
                    }
                    match variable.kind {
                        PrimitiveLiteralKind::Integer => {
                            self.add_integer_literal_constraint(id, literal, rhs.hir_id)?;
                        }
                        PrimitiveLiteralKind::FloatingPoint => {
                            self.add_float_literal_constraint(id, literal, rhs.hir_id)?;
                        }
                        PrimitiveLiteralKind::Bool
                        | PrimitiveLiteralKind::Byte
                        | PrimitiveLiteralKind::Character => return Err(()),
                    }
                    self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
                } else {
                    let check = self.check_initializer_value(rhs, None)?;
                    match check.local_type {
                        LocalType::Concrete(found) => {
                            // A variable already resolved by an earlier
                            // assignment coerces the right side to the
                            // resolved place type; an unresolved one
                            // resolves to the right side's type.
                            match self.literal_variables.get(id).and_then(|v| v.resolved) {
                                Some(expected) => self.check_annotated_path(
                                    LocalType::Concrete(found),
                                    expected,
                                    rhs.hir_id,
                                )?,
                                None => self.check_annotated_path(
                                    LocalType::LiteralVariable(id),
                                    found,
                                    rhs.hir_id,
                                )?,
                            }
                        }
                        // `x = y`/`x = y + 1` — the right side is itself a
                        // literal variable: the two variables share one
                        // group and resolve together, like `x op y`
                        // operand merges.
                        LocalType::LiteralVariable(other)
                        | LocalType::ErrorLiteralVariable(other) => {
                            // A resolved group on either side checks like
                            // its concrete type instead of merging.
                            match (
                                self.literal_variable_group_type(id),
                                self.literal_variable_group_type(other),
                            ) {
                                (Some(expected), Some(found)) => self.check_annotated_path(
                                    LocalType::Concrete(found),
                                    expected,
                                    rhs.hir_id,
                                )?,
                                (Some(expected), None) => self.check_annotated_path(
                                    LocalType::LiteralVariable(other),
                                    expected,
                                    rhs.hir_id,
                                )?,
                                (None, Some(found)) => self.check_annotated_path(
                                    LocalType::LiteralVariable(id),
                                    found,
                                    rhs.hir_id,
                                )?,
                                (None, None) => {
                                    if self.literal_variable_group_root(id)
                                        != self.literal_variable_group_root(other)
                                    {
                                        let (Some(kind), Some(other_kind)) = (
                                            self.literal_variables
                                                .get(id)
                                                .map(|variable| variable.kind),
                                            self.literal_variables
                                                .get(other)
                                                .map(|variable| variable.kind),
                                        ) else {
                                            return Err(());
                                        };
                                        if kind != other_kind {
                                            self.errors.push(PrimitiveBodyError {
                                                node: rhs.hir_id,
                                                kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                                    expected: literal_variable_default_type(kind),
                                                    found: other_kind,
                                                },
                                            });
                                        } else {
                                            self.merge_literal_variables(id, other)?;
                                        }
                                    }
                                }
                            }
                            self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
                        }
                        _ => return Err(()),
                    }
                }
                self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                Ok(())
            }
            // A composite place assigns a composite value: the right side
            // checks against the place shape leaf-wise like a return
            // value checks against the return shape.
            LocalType::Composite(_) => {
                self.check_composite_expr_expected(rhs, place_type)?;
                self.record_expression_type(lhs.hir_id, place_type);
                Ok(())
            }
        }
    }

    /// `place op= e` desugars to `{ let t = e; place = place op t }`
    /// (decisions.md:489). Checking `place op e` against the place type is
    /// equivalent: `t` is a fresh binding whose literal variable resolves
    /// through the operation exactly as `e` does inside `place op e`.
    // `x = x op t` once the desugared `let t = e` binding's type is
    // known: arithmetic and bitwise operands must equal the place type,
    // a shift count must be `U32`, logical operands `Bool`; an
    // unresolved literal-variable right side resolves to the demanded
    // type.
    fn check_assign_op_rhs_local_type(
        &mut self,
        stmt_id: HirId,
        op: BinOp,
        place: PrimTy,
        rhs: &'hir Expr<'hir>,
        rhs_local: LocalType,
    ) -> Result<(), ()> {
        let demanded = match op {
            BinOp::Shl | BinOp::Shr => PrimTy::U32,
            BinOp::And | BinOp::Or => PrimTy::Bool,
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::WrapAdd
            | BinOp::WrapSub
            | BinOp::WrapMul
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor => place,
            _ => return Err(()),
        };
        let right_type = match self.concrete_local_type(rhs_local) {
            Some(primitive) => primitive,
            None => {
                let LocalType::LiteralVariable(other) = rhs_local else {
                    return Err(());
                };
                let joinable = self.literal_variables.get(other).is_some_and(|variable| {
                    variable.resolved.is_none()
                        && match op {
                            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => matches!(
                                variable.kind,
                                PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                            ),
                            BinOp::And | BinOp::Or => variable.kind == PrimitiveLiteralKind::Bool,
                            _ => variable.kind == PrimitiveLiteralKind::Integer,
                        }
                });
                if !joinable {
                    return Err(());
                }
                self.resolve_literal_variable(other, demanded)?;
                demanded
            }
        };
        match op {
            BinOp::Shl | BinOp::Shr => {
                if right_type != demanded {
                    self.errors.push(PrimitiveBodyError {
                        node: rhs.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                            expected: demanded,
                            found: right_type,
                        },
                    });
                }
                if is_integer_primitive(place) {
                    Ok(())
                } else {
                    Err(())
                }
            }
            BinOp::And | BinOp::Or => {
                if right_type != PrimTy::Bool {
                    self.errors.push(PrimitiveBodyError {
                        node: rhs.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                            expected: PrimTy::Bool,
                            found: right_type,
                        },
                    });
                }
                if place == PrimTy::Bool {
                    Ok(())
                } else {
                    Err(())
                }
            }
            _ => {
                if right_type != place {
                    self.errors.push(PrimitiveBodyError {
                        node: rhs.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                            expected: place,
                            found: right_type,
                        },
                    });
                    return Ok(());
                }
                match op {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                        match primitive_arithmetic_result(op, place, right_type) {
                            PrimitiveArithmeticResult::Type(result) => {
                                if result == place {
                                    Ok(())
                                } else {
                                    self.errors.push(PrimitiveBodyError {
                                        node: stmt_id,
                                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                                            expected: place,
                                            found: result,
                                        },
                                    });
                                    Ok(())
                                }
                            }
                            _ => Err(()),
                        }
                    }
                    BinOp::Rem => {
                        if is_integer_primitive(place) {
                            Ok(())
                        } else {
                            self.report_unsupported_float_remainder(stmt_id, place);
                            Ok(())
                        }
                    }
                    _ => {
                        if is_integer_primitive(place) {
                            Ok(())
                        } else {
                            Err(())
                        }
                    }
                }
            }
        }
    }

    fn check_assign_op_stmt(
        &mut self,
        stmt_id: HirId,
        op: BinOp,
        lhs: &'hir Expr<'hir>,
        rhs: &'hir Expr<'hir>,
    ) -> Result<(), ()> {
        let Some((place_type,)) = self.assign_place(lhs)? else {
            return Ok(());
        };
        // A resolved literal variable checks like its concrete type, so a
        // second `x op= e` after an earlier statement resolved `x` keeps
        // working.
        let place_type = match self.concrete_local_type(place_type) {
            Some(concrete) => LocalType::Concrete(concrete),
            None => place_type,
        };
        let LocalType::Concrete(place_type) = place_type else {
            let LocalType::LiteralVariable(id) = place_type else {
                return Err(());
            };
            // `x <<= e`/`x >>= e` desugar to `x = x << e`: the shift keeps
            // `x`'s unresolved integer literal variable as the result, so
            // the right operand is checked as a `U32` shift count exactly
            // like `x << e`.
            if matches!(op, BinOp::Shl | BinOp::Shr) {
                if !self.literal_variables.get(id).is_some_and(|variable| {
                    variable.resolved.is_none() && variable.kind == PrimitiveLiteralKind::Integer
                }) {
                    return Err(());
                }
                if let ExprKind::Lit(literal) = rhs.kind {
                    let Some(kind) = primitive_literal_kind(literal) else {
                        return Err(());
                    };
                    // A non-integer literal count can never unify with the
                    // `U32` count type (spec 6.8.5), so
                    // `check_annotated_literal` reports the mismatch rather
                    // than the shape gating — same rule as `x << true`.
                    self.check_annotated_literal(PrimTy::U32, literal, kind, rhs.hir_id);
                } else {
                    // A non-literal count checks as the desugared `let t =
                    // e` binding: a literal variable resolves to `U32`, a
                    // concrete count must be `U32`. A count mentioning `x`
                    // — `x <<= x - 1` — can resolve `x`'s variable while
                    // it evaluates; the desugar then leaves `x = x << t`
                    // on a concrete place.
                    let rhs_local = self.check_local_path(rhs).ok().or_else(|| {
                        self.check_initializer_value(rhs, None)
                            .ok()
                            .map(|check| check.local_type)
                    });
                    if let Some(place) = self.concrete_local_type(LocalType::LiteralVariable(id)) {
                        let Some(rhs_local) = rhs_local else {
                            return Err(());
                        };
                        self.check_assign_op_rhs_local_type(stmt_id, op, place, rhs, rhs_local)?;
                        self.record_expression_type(rhs.hir_id, rhs_local);
                        self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                        self.record_expression_type(stmt_id, LocalType::Concrete(place));
                        return Ok(());
                    }
                    let right_type = match rhs_local {
                        Some(LocalType::LiteralVariable(other))
                            if self.literal_variables.get(other).is_some_and(|v| {
                                v.resolved.is_none() && v.kind == PrimitiveLiteralKind::Integer
                            }) =>
                        {
                            self.resolve_literal_variable(other, PrimTy::U32)?;
                            PrimTy::U32
                        }
                        _ => rhs_local
                            .and_then(|local_type| self.concrete_local_type(local_type))
                            .filter(|primitive| supports_primitive_literal(*primitive))
                            .ok_or(())?,
                    };
                    if right_type != PrimTy::U32 {
                        self.errors.push(PrimitiveBodyError {
                            node: rhs.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                expected: PrimTy::U32,
                                found: right_type,
                            },
                        });
                    }
                    self.record_expression_type(rhs.hir_id, LocalType::Concrete(right_type));
                }
                self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                self.record_expression_type(stmt_id, LocalType::LiteralVariable(id));
                return Ok(());
            }
            // `x op= literal` on an unresolved literal variable desugars
            // to `x = x op literal`: the result keeps the variable, so the
            // literal becomes another constraint site on it, exactly as
            // `x = literal` does.
            if !matches!(
                op,
                BinOp::Add
                    | BinOp::Sub
                    | BinOp::Mul
                    | BinOp::Div
                    | BinOp::Rem
                    | BinOp::WrapAdd
                    | BinOp::WrapSub
                    | BinOp::WrapMul
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor
            ) {
                return Err(());
            }
            if !matches!(rhs.kind, ExprKind::Lit(_)) {
                // `x op= e` with a concretely typed right operand resolves
                // the variable to the operand's type when the family
                // admits it and the operator exists for that type pair —
                // the `x = x op e` desugar does the same. With an
                // unresolved literal-variable right side the two variables
                // merge instead, like `x op y` in an initializer. Non-path
                // right sides evaluate as the desugared `let t = e`
                // binding's initializer.
                let rhs_local = self.check_local_path(rhs).ok().or_else(|| {
                    self.check_initializer_value(rhs, None)
                        .ok()
                        .map(|check| check.local_type)
                });
                let right_type = rhs_local
                    .as_ref()
                    .and_then(|local_type| self.concrete_local_type(*local_type));
                // A right side mentioning `x` — `x += x + value` — can
                // resolve the place's variable while it evaluates; the
                // desugared `let t = e` then leaves `x = x op t` on a
                // concrete place.
                if let Some(place) = self.concrete_local_type(LocalType::LiteralVariable(id)) {
                    let Some(rhs_local) = rhs_local else {
                        return Err(());
                    };
                    self.check_assign_op_rhs_local_type(stmt_id, op, place, rhs, rhs_local)?;
                    self.record_expression_type(rhs.hir_id, rhs_local);
                    self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                    self.record_expression_type(stmt_id, LocalType::Concrete(place));
                    return Ok(());
                }
                if right_type.is_none() {
                    // The merged pair resolves without an operator check,
                    // so the place's kind must admit the operator for every
                    // type it could resolve to: `+ - * /` on numeric
                    // primitives, the rest on integers only.
                    let kind_eligible =
                        self.literal_variables
                            .get(id)
                            .is_some_and(|variable| match op {
                                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => matches!(
                                    variable.kind,
                                    PrimitiveLiteralKind::Integer
                                        | PrimitiveLiteralKind::FloatingPoint
                                ),
                                _ => variable.kind == PrimitiveLiteralKind::Integer,
                            });
                    if kind_eligible
                        && let Some(LocalType::LiteralVariable(other)) = rhs_local
                        && self
                            .literal_variables
                            .get(other)
                            .is_some_and(|v| v.resolved.is_none())
                    {
                        self.merge_literal_variables(id, other)?;
                        self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
                        self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                        self.record_expression_type(stmt_id, LocalType::LiteralVariable(id));
                        return Ok(());
                    }
                    return Err(());
                }
                let right_type = right_type.unwrap();
                let resolved_type = match op {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                        match primitive_arithmetic_result(op, right_type, right_type) {
                            PrimitiveArithmeticResult::Type(result) => result,
                            _ => return Err(()),
                        }
                    }
                    BinOp::Rem => {
                        if !is_integer_primitive(right_type) {
                            return Err(());
                        }
                        right_type
                    }
                    BinOp::WrapAdd | BinOp::WrapSub | BinOp::WrapMul => {
                        match primitive_wrapping_literal_left_result(
                            op,
                            PrimitiveLiteralKind::Integer,
                            right_type,
                        ) {
                            PrimitiveArithmeticResult::Type(result) => result,
                            _ => return Err(()),
                        }
                    }
                    BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => {
                        match primitive_bitwise_literal_left_result(op, right_type) {
                            PrimitiveArithmeticResult::Type(result) => result,
                            _ => return Err(()),
                        }
                    }
                    _ => return Err(()),
                };
                self.resolve_literal_variable(id, resolved_type)?;
                self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
                self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                self.record_expression_type(stmt_id, LocalType::LiteralVariable(id));
                return Ok(());
            }
            let ExprKind::Lit(literal) = rhs.kind else {
                return Err(());
            };
            let Some(variable) = self.literal_variables.get(id) else {
                return Err(());
            };
            if primitive_literal_kind(literal) != Some(variable.kind) {
                // `x op= literal` desugars to `x = x op literal`, whose
                // right operand checks against `x`'s type — and a literal
                // of another family never unifies with the variable's
                // family (spec 6.3), so the compound assignment mismatches
                // no matter which type the variable later resolves to.
                // The expected side names the family default like the
                // plain-assignment recovery does.
                self.errors.push(PrimitiveBodyError {
                    node: rhs.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                        expected: ScalarType::Primitive(literal_variable_default_type(
                            variable.kind,
                        )),
                        found: scalar_literal_kind(literal),
                    },
                });
                self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
                self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
                self.record_expression_type(stmt_id, LocalType::LiteralVariable(id));
                return Ok(());
            }
            match variable.kind {
                PrimitiveLiteralKind::Integer => {
                    self.add_integer_literal_constraint(id, literal, rhs.hir_id)?;
                }
                PrimitiveLiteralKind::FloatingPoint => {
                    // Remainder, wrapping, and bitwise operators have no
                    // float implementation; the desugared `x = x op lit`
                    // reports the operator, and the literal still joins the
                    // variable as a constraint site.
                    if !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
                        self.report_operator_not_supported(
                            stmt_id,
                            op,
                            PrimitiveOperatorOperand::FloatingPointLiteral,
                        );
                    }
                    self.add_float_literal_constraint(id, literal, rhs.hir_id)?;
                }
                PrimitiveLiteralKind::Bool
                | PrimitiveLiteralKind::Byte
                | PrimitiveLiteralKind::Character => return Err(()),
            }
            self.record_expression_type(rhs.hir_id, LocalType::LiteralVariable(id));
            self.record_expression_type(lhs.hir_id, LocalType::LiteralVariable(id));
            self.record_expression_type(stmt_id, LocalType::LiteralVariable(id));
            return Ok(());
        };
        if !matches!(rhs.kind, ExprKind::Lit(_) | ExprKind::Path(_)) {
            // `x op= e` desugars to `{ let t = e; x = x op t }`: the
            // operand checkers only accept operand shapes, so the
            // binding type is checked directly.
            let rhs_local = self.check_initializer_value(rhs, None)?.local_type;
            self.check_assign_op_rhs_local_type(stmt_id, op, place_type, rhs, rhs_local)?;
            self.record_expression_type(rhs.hir_id, rhs_local);
            self.record_expression_type(lhs.hir_id, LocalType::Concrete(place_type));
            self.record_expression_type(stmt_id, LocalType::Concrete(place_type));
            return Ok(());
        }
        let result = match op {
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::WrapAdd
            | BinOp::WrapSub
            | BinOp::WrapMul => self.check_arithmetic(op, lhs, rhs, stmt_id)?,
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => {
                self.check_bitwise(op, lhs, rhs, stmt_id)?
            }
            BinOp::Shl | BinOp::Shr => self.check_shift(op, lhs, rhs, stmt_id, true)?,
            BinOp::And | BinOp::Or => self.check_logical(op, lhs, rhs)?,
            _ => self.check_comparison(op, lhs, rhs)?,
        };
        self.check_annotated_path(result, place_type, stmt_id)?;
        self.record_expression_type(lhs.hir_id, LocalType::Concrete(place_type));
        self.record_expression_type(stmt_id, LocalType::Concrete(place_type));
        Ok(())
    }

    /// Checks an admissible value expression in a `let` initializer or the
    /// right-hand side of an assignment — a coercion site when `annotation`
    /// carries the expected type. The deferred-operator flags let the `let`
    /// path keep its provenance tracking; an assignment ignores them because
    /// its target already has a concrete type.
    // A `Str`-yielding branch block: `unsafe` blocks stay gated, each
    // statement checks like a body statement, and the tail yields
    // `Str` through `check_str_branch_tail`.
    /// f-string interpolation (spec 6.20.3): the expression types as
    /// `Str` in the stage-0 kernel. Each interpolation argument must
    /// type as a primitive scalar or `Str` — the stage-0 formattable
    /// set standing in for the `Format` impls trait resolution will
    /// select in stage 2. Format specifiers are not yet validated
    /// (their known set is a library-level question, §16.14).
    fn check_format_string(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        let ExprKind::FormatString(pieces) = expression.kind else {
            return Err(());
        };
        self.record_expression_type(expression.hir_id, LocalType::Str);
        for piece in pieces {
            let FmtPiece::Arg { expr, .. } = piece else {
                continue;
            };
            match expr.kind {
                ExprKind::Lit(literal) => {
                    if matches!(literal, Lit::ByteStr(_)) {
                        return Err(());
                    }
                    let range_check_type = match literal {
                        Lit::Int { .. } => Some(PrimTy::I64),
                        Lit::Float { .. } => Some(PrimTy::F64),
                        _ => None,
                    };
                    if let Some(range_expected) = range_check_type
                        && let Some(found) = primitive_literal_kind(literal)
                        && crate::typeck::literal::check_primitive_literal(
                            range_expected,
                            literal,
                            self.input.symbols,
                            self.input.pointer_width,
                        ) == crate::typeck::literal::PrimitiveLiteralResult::OutOfRange
                    {
                        self.errors.push(PrimitiveBodyError {
                            node: expr.hir_id,
                            kind: PrimitiveBodyErrorKind::LiteralOutOfRange {
                                expected: range_expected,
                                found,
                            },
                        });
                    }
                }
                ExprKind::Path(_) => match self.check_local_path(expr)? {
                    LocalType::Concrete(_) | LocalType::Str => {}
                    LocalType::LiteralVariable(_) => {}
                    _ => return Err(()),
                },
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn check_str_branch_block(&mut self, block: &Block<'hir>) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        for stmt in block.stmts {
            self.check_stmt(stmt)?;
        }
        // Diverging exits (`return`/`break`/`continue`) never yield a
        // value into the `Str` position: a tail-less block containing
        // a diverging statement, or a diverging tail expression, closes
        // the branch like `check_stmt_block` does for statement blocks.
        let Some(tail) = block.tail else {
            let diverges = block.stmts.iter().any(|stmt| {
                matches!(
                    stmt.kind,
                    StmtKind::Expr(expression)
                        if matches!(
                            expression.kind,
                            ExprKind::Return(..)
                                | ExprKind::Break { .. }
                                | ExprKind::Continue { .. }
                        )
                )
            });
            return if diverges { Ok(()) } else { Err(()) };
        };
        match tail.kind {
            ExprKind::Return(value) => self.check_return(tail.hir_id, value),
            ExprKind::Break { label, value } => self.check_break(tail.hir_id, label, value),
            ExprKind::Continue { label } => self.check_continue(tail.hir_id, label),
            _ => self.check_str_branch_tail(tail),
        }
    }

    // `Str`-yielding tail shapes in `if`/`else` branches: a `Str`
    // literal, a `Str` local, a `Str` field projection, or a nested
    // block/`if` whose own tail qualifies. Other shapes report the
    // `Str` mismatch the primary checker would, or stay gated.
    fn check_str_branch_tail(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        self.validate_projection_bases_in(expression)?;
        match expression.kind {
            ExprKind::Lit(Lit::Str(_)) => {
                self.record_expression_type(expression.hir_id, LocalType::Str);
                Ok(())
            }
            ExprKind::FormatString(_) => self.check_format_string(expression),
            ExprKind::Lit(literal) => {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                        expected: ScalarType::Str,
                        found: scalar_literal_kind(literal),
                    },
                });
                Ok(())
            }
            ExprKind::Path(_) => {
                // A `Str` parameter/local binds in `str_bindings`, not
                // always in `known_bindings` — check the shared set
                // first so `if flag { text } else { "b" }` resolves.
                if self
                    .plain_local_path_binding(expression)
                    .is_some_and(|binding| {
                        self.input
                            .str_bindings
                            .is_some_and(|bindings| bindings.contains(&binding))
                    })
                {
                    self.record_expression_type(expression.hir_id, LocalType::Str);
                    return Ok(());
                }
                match self.check_local_path(expression)? {
                    // A composite value never coerces to `Str` — a
                    // certain mismatch naming the composite type, not a
                    // gate. Nominal values stay gated: the found side
                    // cannot display nominal types yet.
                    found_type @ LocalType::Composite(_) => {
                        let Some(tree) = self.composite_shape_tree(found_type) else {
                            return Err(());
                        };
                        self.errors.push(PrimitiveBodyError {
                            node: expression.hir_id,
                            kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                                expected: ScalarType::Str,
                                found: tree,
                            },
                        });
                        Ok(())
                    }
                    LocalType::Nominal(_) => return Err(()),
                    LocalType::Str => Ok(()),
                    LocalType::Concrete(found) => {
                        self.errors.push(PrimitiveBodyError {
                            node: expression.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                expected: ScalarType::Str,
                                found: ScalarType::Primitive(found),
                            },
                        });
                        Ok(())
                    }
                    LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                        let Some(variable) = self.literal_variables.get(id) else {
                            return Err(());
                        };
                        match variable.resolved {
                            Some(found) => self.errors.push(PrimitiveBodyError {
                                node: expression.hir_id,
                                kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                    expected: ScalarType::Str,
                                    found: ScalarType::Primitive(found),
                                },
                            }),
                            None => self.errors.push(PrimitiveBodyError {
                                node: expression.hir_id,
                                kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                    expected: ScalarType::Str,
                                    found: ScalarLiteralKind::Primitive(variable.kind),
                                },
                            }),
                        }
                        Ok(())
                    }
                    LocalType::Error(_) => Ok(()),
                }
            }
            ExprKind::Field { .. }
                if matches!(
                    self.input
                        .str_self_field_projections
                        .and_then(|fields| fields.get(&expression.hir_id))
                        .copied(),
                    Some("`Str`")
                ) || self.const_path_local_type(expression) == Some(LocalType::Str) =>
            {
                self.record_expression_type(expression.hir_id, LocalType::Str);
                Ok(())
            }
            ExprKind::Block(block) => self.check_str_branch_block(block),
            ExprKind::If { cond, then, els } => {
                self.check_if_condition(cond)?;
                self.check_str_branch_block(then)?;
                let Some(els) = els else {
                    return Err(());
                };
                self.check_str_branch_tail(els)
            }
            ExprKind::Match {
                scrutinee,
                arms,
                source,
            } => self
                .check_match_tail(scrutinee, arms, source, LocalType::Str)
                .map(|_| ()),
            // A `loop` tail yielding `Str` break values: `β` seeds to
            // `Str`, so each `break` value checks against it.
            ExprKind::Loop {
                body,
                label,
                source,
            } => {
                if source != LoopSource::Loop {
                    return Err(());
                }
                self.check_loop_value(expression.hir_id, body, label, LoopBreakState::Str)
                    .map(|_| ())
            }
            // Diverging expressions never yield into the `Str`
            // position; `check_return`/`check_break`/`check_continue`
            // still validate them in place.
            ExprKind::Return(value) => self.check_return(expression.hir_id, value),
            ExprKind::Break { label, value } => self.check_break(expression.hir_id, label, value),
            ExprKind::Continue { label } => self.check_continue(expression.hir_id, label),
            _ => self.check_str_branch_tail_mismatch(expression),
        }
    }

    // A branch tail that resolves to a non-`Str` type still reports
    // the `Str` mismatch instead of gating: `value.len()` in a `Str`
    // join is `expected `Str`, found `USize``, not unsupported.
    fn check_str_branch_tail_mismatch(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        let local_type = match expression.kind {
            ExprKind::Call { .. } => self.check_direct_call(expression)?,
            ExprKind::Field { .. } => match self
                .input
                .self_field_projections
                .and_then(|fields| fields.get(&expression.hir_id))
            {
                Some(primitive) => LocalType::Concrete(*primitive),
                None => self.const_path_local_type(expression).ok_or(())?,
            },
            // Any other resolvable expression (operand trees) still
            // reports the `Str` mismatch with its resolved type
            // instead of gating — `break n + 1` under a `Str` `β` is
            // `expected `Str`, found `I32``.
            _ => match self.input.return_type {
                Some(return_type) => self.check_expr_value(expression, return_type)?,
                None => return Err(()),
            },
        };
        match local_type {
            LocalType::Composite(_) | LocalType::Nominal(_) => return Err(()),
            LocalType::Concrete(found) => self.errors.push(PrimitiveBodyError {
                node: expression.hir_id,
                kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                    expected: ScalarType::Str,
                    found: ScalarType::Primitive(found),
                },
            }),
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let Some(variable) = self.literal_variables.get(id) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: match variable.resolved {
                        Some(found) => PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarType::Primitive(found),
                        },
                        None => PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Str,
                            found: ScalarLiteralKind::Primitive(variable.kind),
                        },
                    },
                });
            }
            LocalType::Str | LocalType::Error(_) => {}
        }
        Ok(())
    }

    // Mirror of `check_str_branch_block`'s admission: a safe block
    // whose statements are `let`s/`assert`s the checker handles and
    // whose tail is `Str`-shaped. `let` statements inside the block
    // seed the `Str` set the tail resolves against (`let t = "x"` then
    // `t` as the tail).
    fn str_branch_block_shaped_in(
        &mut self,
        block: &Block<'hir>,
        str_bindings: &HashSet<BindingId>,
        fuel: &mut usize,
    ) -> bool {
        if block.safety != Safety::Safe {
            return false;
        }
        let mut inner = str_bindings.clone();
        for stmt in block.stmts {
            match stmt.kind {
                StmtKind::Let { pat, ty, init, .. } => {
                    let str_annotated = ty.is_some_and(|ty| {
                        self.input
                            .str_annotations
                            .is_some_and(|annotations| annotations.contains(&ty.hir_id))
                    });
                    if let PatKind::Binding { binding, .. } = pat.kind {
                        if str_annotated
                            || (ty.is_none() && self.str_shaped_initializer_in(init, &inner, fuel))
                        {
                            inner.insert(binding);
                        }
                    }
                }
                StmtKind::Assert { .. } => {}
                // `return`/`break`/`continue` statements diverge —
                // `check_stmt` validates them like any other body
                // statement.
                StmtKind::Expr(expression)
                    if matches!(
                        expression.kind,
                        ExprKind::Return(..) | ExprKind::Break { .. } | ExprKind::Continue { .. }
                    ) => {}
                _ => return false,
            }
        }
        block
            .tail
            .is_some_and(|tail| self.str_shaped_initializer_in(tail, &inner, fuel))
    }

    // Whether an unannotated initializer yields `Str`: a `Str` literal,
    // a `Str` local, a `Str` field projection, a block/`if` whose
    // branches all do, or a `match` over a `Str` scrutinee whose arms
    // all yield a `Str` bound path. Mirrors the driver's
    // `str_shaped_local_init` so admitted bodies never gate inside.
    fn str_shaped_initializer(&mut self, init: &Expr<'hir>) -> bool {
        // Each top-level probe gets a fresh scan budget so nested
        // `loop` bodies multiply at most `STR_LOOP_SCAN_FUEL` block
        // scans — deep `let a = loop { .. }` chains degrade to gated
        // rather than unbounded work.
        let mut fuel = STR_LOOP_SCAN_FUEL;
        match self.input.str_bindings {
            Some(bindings) => self.str_shaped_initializer_in(init, bindings, &mut fuel),
            None => self.str_shaped_initializer_in(init, &HashSet::new(), &mut fuel),
        }
    }

    fn str_shaped_initializer_in(
        &mut self,
        init: &Expr<'hir>,
        str_bindings: &HashSet<BindingId>,
        fuel: &mut usize,
    ) -> bool {
        match init.kind {
            ExprKind::Lit(Lit::Str(_)) => true,
            // `local_paths` is keyed by the path's id, not the
            // enclosing expression's — resolve the binding first.
            ExprKind::Path(_) => self.plain_local_path_binding(init).is_some_and(|binding| {
                // Inner `let` bindings in branch blocks live in
                // `known_bindings` after `check_stmt` runs, not in
                // the input `str_bindings` set.
                str_bindings.contains(&binding)
                    || matches!(self.known_bindings.get(&binding), Some(LocalType::Str))
            }),
            ExprKind::Field { .. } => matches!(
                self.input
                    .str_self_field_projections
                    .and_then(|fields| fields.get(&init.hir_id))
                    .copied(),
                Some("`Str`")
            ),
            // A `-> Str` call yields a `Str` local — the checker still
            // validates the call's arity and arguments at its own site.
            ExprKind::Call {
                callee, base: None, ..
            } => self
                .input
                .call_signatures
                .and_then(|signatures| signatures.get(&init.hir_id))
                .is_some_and(|signature| {
                    signature.callee == callee.hir_id
                        && signature.output == PrimitiveCallOutput::Str
                }),
            ExprKind::Block(block) => self.str_branch_block_shaped_in(block, str_bindings, fuel),
            ExprKind::If { then, els, .. } => {
                // A diverging branch is neutral — it never yields, so
                // `if c { "a" } else { return 1 }` is `Str`-shaped. Each
                // branch is evaluated once: a nested `if` chain must
                // not re-scan it.
                let then_str = self.str_branch_block_shaped_in(then, str_bindings, fuel);
                let els_str =
                    els.is_some_and(|els| self.str_shaped_initializer_in(els, str_bindings, fuel));
                (then_str || els_str)
                    && (then_str || self.str_diverging_block_in(then))
                    && (els_str || els.is_some_and(|els| self.str_diverging_init_in(els)))
            }
            // `any`, not `all`: the kernel diagnoses non-`Str` arms
            // (`{ _ => 1 }` in a `Str` join) instead of gating.
            // Diverging arms are neutral — they never yield `Str`, so
            // they neither admit nor disqualify the `match`.
            ExprKind::Match { arms, .. } => {
                !arms.is_empty()
                    && arms
                        .iter()
                        .any(|arm| self.str_shaped_initializer_in(arm.body, str_bindings, fuel))
            }
            // `loop` is `Str`-shaped when some `break` belonging to it
            // carries a `Str`-shaped value. A nested `loop`'s `break`s
            // bind to the inner frame, so nested loop bodies are not
            // scanned (a labeled `break 'outer` inside one is missed —
            // bounded, and the kernel still validates the body).
            ExprKind::Loop { body, source, .. } => {
                // Descending into a nested `loop` body is the only
                // scan that can multiply — same-frame `if`/`block`/
                // `match` nests are linear and stay free.
                source == LoopSource::Loop && *fuel > 0 && {
                    *fuel -= 1;
                    self.str_break_value_in_block(body, str_bindings, fuel)
                }
            }
            _ => false,
        }
    }

    // Whether any `break` that binds to this loop's frame carries a
    // `Str`-shaped value — `if`/`match`/block nests stay in the same
    // frame; a nested `loop`'s `break`s do not.
    fn str_break_value_in_block(
        &mut self,
        block: &Block<'hir>,
        str_bindings: &HashSet<BindingId>,
        fuel: &mut usize,
    ) -> bool {
        // `let` statements inside the loop body seed the `Str` set the
        // `break` values resolve against (`let t = "x"` then `break t`).
        let mut inner = str_bindings.clone();
        for stmt in block.stmts {
            if let StmtKind::Let { pat, ty, init, .. } = stmt.kind {
                if let PatKind::Binding { binding, .. } = pat.kind {
                    let str_annotated = ty.is_some_and(|ty| {
                        self.input
                            .str_annotations
                            .is_some_and(|annotations| annotations.contains(&ty.hir_id))
                    });
                    if str_annotated
                        || (ty.is_none() && self.str_shaped_initializer_in(init, &inner, fuel))
                    {
                        inner.insert(binding);
                    }
                }
            }
        }
        block.stmts.iter().any(|stmt| match stmt.kind {
            StmtKind::Expr(expression) => self.str_break_value_in_expr(expression, &inner, fuel),
            StmtKind::Let { init, .. } => self.str_break_value_in_expr(init, &inner, fuel),
            _ => false,
        }) || block
            .tail
            .is_some_and(|tail| self.str_break_value_in_expr(tail, &inner, fuel))
    }

    fn str_break_value_in_expr(
        &mut self,
        expression: &Expr<'hir>,
        str_bindings: &HashSet<BindingId>,
        fuel: &mut usize,
    ) -> bool {
        match expression.kind {
            ExprKind::Break {
                value: Some(value), ..
            } => {
                self.str_shaped_initializer_in(value, str_bindings, fuel)
                    || self.str_break_value_in_expr(value, str_bindings, fuel)
            }
            ExprKind::Block(block) => self.str_break_value_in_block(block, str_bindings, fuel),
            ExprKind::If { then, els, .. } => {
                self.str_break_value_in_block(then, str_bindings, fuel)
                    || els.is_some_and(|els| self.str_break_value_in_expr(els, str_bindings, fuel))
            }
            ExprKind::Match { arms, .. } => arms
                .iter()
                .any(|arm| self.str_break_value_in_expr(arm.body, str_bindings, fuel)),
            _ => false,
        }
    }

    // Whether an expression position can never produce a value: a
    // `return`/`break`/`continue` expression, or a block/`if` whose own
    // value position diverges (a block ending in `return` diverges; one
    // with a diverging statement then a tail does not — its tail still
    // yields).
    fn str_diverging_init_in(&mut self, init: &Expr<'hir>) -> bool {
        match init.kind {
            ExprKind::Return(..) | ExprKind::Break { .. } | ExprKind::Continue { .. } => true,
            ExprKind::Block(block) => self.str_diverging_block_in(block),
            ExprKind::If { then, els, .. } => {
                self.str_diverging_block_in(then)
                    && els.is_some_and(|els| self.str_diverging_init_in(els))
            }
            _ => false,
        }
    }

    fn str_diverging_block_in(&mut self, block: &Block<'hir>) -> bool {
        match block.tail {
            Some(tail) => self.str_diverging_init_in(tail),
            None => block.stmts.iter().any(|stmt| {
                matches!(
                    stmt.kind,
                    StmtKind::Expr(expression)
                        if matches!(
                            expression.kind,
                            ExprKind::Return(..)
                                | ExprKind::Break { .. }
                                | ExprKind::Continue { .. }
                        )
                )
            }),
        }
    }

    /// `t.N` resolves at the first tuple type of arity `> N` (spec
    /// 6.6.2). Out-of-range indices report `TUPLE_INDEX_OUT_OF_RANGE`;
    /// non-tuple bases stay gated with the reference chain the spec
    /// resolves through.
    fn check_tuple_field_projection(
        &mut self,
        base: &'hir Expr<'hir>,
        index: Option<u32>,
        node: HirId,
    ) -> Result<LocalType, ()> {
        let base_type = self.check_operand_local_type(base)?;
        // An error base already reported its diagnostic — propagate it
        // instead of gating, so `t.5.0` keeps the out-of-range error.
        if let LocalType::Error(_) = base_type {
            return Ok(base_type);
        }
        let LocalType::Composite(composite) = base_type else {
            return Err(());
        };
        let Some(CompositeType::Tuple(elements)) = self.composite_types.get(composite) else {
            return Err(());
        };
        // An index that does not fit `u32` lowers to `None` and exceeds
        // every possible tuple arity, so it is out of range (spec 6.6.2);
        // malformed digits are rejected by earlier stages instead.
        let Some(element_type) = index.and_then(|index| elements.get(index as usize)) else {
            self.errors.push(PrimitiveBodyError {
                node,
                kind: PrimitiveBodyErrorKind::TupleIndexOutOfRange,
            });
            return Ok(LocalType::Error(None));
        };
        let element_type = *element_type;
        self.record_expression_type(node, element_type);
        Ok(element_type)
    }

    /// Built-in indexing (spec 6.7.1): the container must be an array
    /// composite and the index `USize` or an unresolved integer-literal
    /// variable, which unifies with `USize`. The bounds check is a
    /// runtime panic, so a constant out-of-bounds index is not a
    /// compile-time error. Trait-based indexing stays gated.
    fn check_builtin_index(
        &mut self,
        base: &'hir Expr<'hir>,
        index: &'hir Expr<'hir>,
    ) -> Result<LocalType, ()> {
        let base_type = self.check_operand_local_type(base)?;
        if let LocalType::Error(_) = base_type {
            return Ok(base_type);
        }
        let LocalType::Composite(composite) = base_type else {
            return Err(());
        };
        let Some(CompositeType::Array { elem, .. }) = self.composite_types.get(composite) else {
            return Err(());
        };
        let elem = *elem;
        // The index synthesizes separately (spec 6.7.1 step 2): integer
        // literals unify with `USize`; concrete `USize` operands fit;
        // scalar mismatches diagnose at the operand. Nominal and
        // composite operands may be trait-based indexing instead, so
        // those stay gated for that slice.
        if let ExprKind::Lit(literal) = index.kind {
            if primitive_literal_kind(literal) == Some(PrimitiveLiteralKind::Integer) {
                let local_type = self.local_type_for_unannotated_literal(
                    literal,
                    PrimitiveLiteralKind::Integer,
                    index.hir_id,
                );
                if let LocalType::LiteralVariable(id) = local_type {
                    self.resolve_literal_variable(id, PrimTy::USize)?;
                }
                self.record_expression_type(index.hir_id, LocalType::Concrete(PrimTy::USize));
                return Ok(elem);
            }
            // Built-in indexing checks the operand against `USize`
            // (spec 6.7.1). A non-integer literal can never satisfy that
            // expectation, so report it at the operand and recover with
            // the element type instead of discarding the whole body shape.
            self.errors.push(PrimitiveBodyError {
                node: index.hir_id,
                kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                    expected: ScalarType::Primitive(PrimTy::USize),
                    found: scalar_literal_kind(literal),
                },
            });
            return Ok(elem);
        }
        match self.check_operand_local_type(index)? {
            // `!` coerces to the index type like every other type — a
            // diverging index never reaches the bounds check.
            LocalType::Concrete(PrimTy::USize | PrimTy::Never) => Ok(elem),
            LocalType::Concrete(found) => {
                self.errors.push(PrimitiveBodyError {
                    node: index.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: PrimTy::USize,
                        found,
                    },
                });
                Ok(elem)
            }
            LocalType::Str => {
                self.errors.push(PrimitiveBodyError {
                    node: index.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Primitive(PrimTy::USize),
                        found: ScalarType::Str,
                    },
                });
                Ok(elem)
            }
            // Nominal and composite operands may belong to the trait-based
            // indexing slice (range indexing above all), so they stay gated
            // rather than reporting as builtin-index mismatches.
            LocalType::Nominal(_) | LocalType::Composite(_) => Err(()),
            // The index already carries its own diagnostic; the array's
            // element type is still exact, so recovery can continue
            // without cascading a second error at the projection.
            LocalType::Error(_) => Ok(elem),
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                // A use earlier in source order may already have fixed
                // the literal group (`take_u32(i)` before `xs[i]`). That
                // fixed type is the operand type now; only an unresolved
                // integer variable unifies with `USize` here.
                if let Some(found) = self.literal_variable_group_type(id) {
                    if found == PrimTy::USize {
                        return Ok(elem);
                    }
                    self.errors.push(PrimitiveBodyError {
                        node: index.hir_id,
                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                            expected: PrimTy::USize,
                            found,
                        },
                    });
                    return Ok(elem);
                }
                let literal_kind = self.literal_variables.get(id).map(|variable| variable.kind);
                if let Some(kind) =
                    literal_kind.filter(|kind| *kind != PrimitiveLiteralKind::Integer)
                {
                    // Only integer literal variables can unify with
                    // `USize`; an unresolved float variable is already a
                    // certain family mismatch even though it has not
                    // defaulted to `F64` yet.
                    self.errors.push(PrimitiveBodyError {
                        node: index.hir_id,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Primitive(PrimTy::USize),
                            found: ScalarLiteralKind::Primitive(kind),
                        },
                    });
                    return Ok(elem);
                }
                self.resolve_literal_variable(id, PrimTy::USize)?;
                Ok(elem)
            }
        }
    }

    /// Unify the element types of an array literal (spec 6.3.1): every
    /// element coerces to one shared type. Elements check in source
    /// order — so `[x, n, -n]` resolves `n` against the anchor before
    /// `-n` is checked — while literals seen before the anchor wait in
    /// a pending list and resolve against it when it arrives, keeping
    /// unification independent of source order (`[1, 2.5, x]` and
    /// `[x, 1, 2.5]` diagnose identically). A concrete element anchors
    /// the join — literal elements resolve against it with the usual
    /// range check — and same-family literal elements merge into one
    /// inference group. Composite elements, `Str` mixes and
    /// cross-family literal pairs without a concrete anchor stay gated
    /// for a later slice.
    fn check_array_literal_elements(&mut self, elements: &[Expr<'hir>]) -> Result<LocalType, ()> {
        let mut join: Option<LocalType> = None;
        // Literal variables checked before any anchor, with the node
        // their mismatch belongs to. Same-family variables share the
        // join's merge group; cross-family ones wait here too — the
        // anchor's arrival decides whether they resolve or mismatch.
        let mut pending_literals: Vec<(usize, HirId)> = Vec::new();
        for element in elements {
            let element_type = self.check_initializer_value(element, None)?.local_type;
            join = Some(self.unify_array_element_type(
                join,
                element_type,
                element.hir_id,
                &mut pending_literals,
            )?);
        }
        // Literals still pending never met an anchor: same-family groups
        // default like any unresolved literal; cross-family stragglers
        // have no type to name in a diagnostic yet and stay gated.
        if pending_literals.is_empty() {
            return join.ok_or(());
        }
        if matches!(join, Some(LocalType::LiteralVariable(_))) {
            let join_kind = match join {
                Some(LocalType::LiteralVariable(id)) => {
                    self.literal_variables.get(id).map(|variable| variable.kind)
                }
                _ => None,
            };
            let all_same_family = pending_literals.iter().all(|(id, _)| {
                self.literal_variables
                    .get(*id)
                    .map(|variable| Some(variable.kind) == join_kind)
                    .unwrap_or(false)
            });
            if all_same_family {
                return join.ok_or(());
            }
        }
        Err(())
    }

    fn unify_array_element_type(
        &mut self,
        join: Option<LocalType>,
        element_type: LocalType,
        node: HirId,
        pending_literals: &mut Vec<(usize, HirId)>,
    ) -> Result<LocalType, ()> {
        let Some(join) = join else {
            if let LocalType::LiteralVariable(id) = element_type {
                pending_literals.push((id, node));
            }
            return Ok(element_type);
        };
        // Errors already reported on either side keep inference going on
        // the healthy side instead of cascading.
        if matches!(
            join,
            LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
        ) {
            return Ok(element_type);
        }
        if matches!(
            element_type,
            LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
        ) {
            return Ok(join);
        }
        // A concrete or `Str` element anchors the group wherever it
        // appears: every pending literal resolves against it in place.
        let anchor = match element_type {
            LocalType::Concrete(primitive) => Some(ScalarType::Primitive(primitive)),
            LocalType::Str => Some(ScalarType::Str),
            _ => None,
        };
        // The direct comparison below resolves or reports the literal
        // group it touches; the pending drain must not re-resolve (and
        // re-report) that same group when the anchor arrives.
        let mut handled_group_root: Option<usize> = None;
        let result = match (join, element_type) {
            (LocalType::Concrete(left), LocalType::Concrete(right)) => {
                if left == right {
                    Ok(join)
                } else {
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                            expected: ScalarType::Primitive(left),
                            found: ScalarType::Primitive(right),
                        },
                    });
                    Ok(join)
                }
            }
            (LocalType::Str, LocalType::Str) => Ok(LocalType::Str),
            // `expected` is the established join type — an element added
            // later must fit it, so the mismatch names the join on the
            // expected side whichever concrete-ish side it is on.
            (LocalType::Str, LocalType::Concrete(found)) => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Str,
                        found: ScalarType::Primitive(found),
                    },
                });
                Ok(LocalType::Str)
            }
            (LocalType::Concrete(expected), LocalType::Str) => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Primitive(expected),
                        found: ScalarType::Str,
                    },
                });
                Ok(LocalType::Concrete(expected))
            }
            (LocalType::Str, LocalType::LiteralVariable(id)) => {
                handled_group_root = Some(self.literal_variable_group_root(id));
                let kind = self
                    .literal_variables
                    .get(id)
                    .map(|variable| variable.kind)
                    .unwrap_or(PrimitiveLiteralKind::Integer);
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                        expected: ScalarType::Str,
                        found: ScalarLiteralKind::Primitive(kind),
                    },
                });
                Ok(LocalType::Str)
            }
            (LocalType::LiteralVariable(id), LocalType::Str) => {
                handled_group_root = Some(self.literal_variable_group_root(id));
                let kind = self
                    .literal_variables
                    .get(id)
                    .map(|variable| variable.kind)
                    .unwrap_or(PrimitiveLiteralKind::Integer);
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::LiteralScalarTypeMismatch {
                        expected: ScalarLiteralKind::Primitive(kind),
                        found: ScalarType::Str,
                    },
                });
                Ok(LocalType::Str)
            }
            (LocalType::Concrete(expected), LocalType::LiteralVariable(id)) => {
                handled_group_root = Some(self.literal_variable_group_root(id));
                if self.resolve_literal_variable(id, expected).is_ok() {
                    Ok(LocalType::Concrete(expected))
                } else {
                    let kind = self
                        .literal_variables
                        .get(id)
                        .map(|variable| variable.kind)
                        .unwrap_or(PrimitiveLiteralKind::Integer);
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: ScalarType::Primitive(expected),
                            found: ScalarLiteralKind::Primitive(kind),
                        },
                    });
                    Ok(LocalType::Concrete(expected))
                }
            }
            (LocalType::LiteralVariable(id), LocalType::Concrete(concrete)) => {
                handled_group_root = Some(self.literal_variable_group_root(id));
                if self.resolve_literal_variable(id, concrete).is_ok() {
                    Ok(LocalType::Concrete(concrete))
                } else {
                    let kind = self
                        .literal_variables
                        .get(id)
                        .map(|variable| variable.kind)
                        .unwrap_or(PrimitiveLiteralKind::Integer);
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::LiteralScalarTypeMismatch {
                            expected: ScalarLiteralKind::Primitive(kind),
                            found: ScalarType::Primitive(concrete),
                        },
                    });
                    Ok(LocalType::Concrete(concrete))
                }
            }
            (LocalType::LiteralVariable(left), LocalType::LiteralVariable(right)) => {
                if left == right {
                    // `[n, n]` — the same variable appears twice; merging
                    // it into itself would cycle the merge chain.
                    return Ok(LocalType::LiteralVariable(right));
                }
                let left_resolved = self
                    .literal_variables
                    .get(left)
                    .and_then(|variable| variable.resolved);
                let right_resolved = self
                    .literal_variables
                    .get(right)
                    .and_then(|variable| variable.resolved);
                match (left_resolved, right_resolved) {
                    (Some(left_type), Some(right_type)) => {
                        if left_type != right_type {
                            self.errors.push(PrimitiveBodyError {
                                node,
                                kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                    expected: ScalarType::Primitive(left_type),
                                    found: ScalarType::Primitive(right_type),
                                },
                            });
                        }
                        Ok(LocalType::LiteralVariable(right))
                    }
                    // A resolved variable anchors the group like a concrete
                    // element: the other side resolves against it so its
                    // literal still range-checks (`[300, n]` at `U8`).
                    (Some(left_type), None) => {
                        if self.resolve_literal_variable(right, left_type).is_err() {
                            let kind = self
                                .literal_variables
                                .get(right)
                                .map(|variable| variable.kind)
                                .unwrap_or(PrimitiveLiteralKind::Integer);
                            self.errors.push(PrimitiveBodyError {
                                node,
                                kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                    expected: ScalarType::Primitive(left_type),
                                    found: ScalarLiteralKind::Primitive(kind),
                                },
                            });
                        }
                        Ok(LocalType::LiteralVariable(right))
                    }
                    (None, Some(right_type)) => {
                        if self.resolve_literal_variable(left, right_type).is_err() {
                            let kind = self
                                .literal_variables
                                .get(left)
                                .map(|variable| variable.kind)
                                .unwrap_or(PrimitiveLiteralKind::Integer);
                            self.errors.push(PrimitiveBodyError {
                                node,
                                kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                                    expected: ScalarType::Primitive(right_type),
                                    found: ScalarLiteralKind::Primitive(kind),
                                },
                            });
                        }
                        Ok(LocalType::LiteralVariable(right))
                    }
                    (None, None) => {
                        let left_kind = self
                            .literal_variables
                            .get(left)
                            .map(|variable| variable.kind);
                        let right_kind = self
                            .literal_variables
                            .get(right)
                            .map(|variable| variable.kind);
                        if left_kind.is_some() && left_kind == right_kind {
                            // Same literal family: merge into one inference
                            // group so a later constraint resolves every
                            // element together. The merge links group
                            // roots and never cycles.
                            // The shared kernel merge normalizes both
                            // sides to their group roots and refuses
                            // links that would close a cycle.
                            let _ = self.merge_literal_variables(left, right);
                            pending_literals.push((right, node));
                            Ok(LocalType::LiteralVariable(left))
                        } else {
                            // Cross-family literal pairs cannot merge, but
                            // a concrete anchor later in the array still
                            // decides them — the element waits in the
                            // pending list instead of gating the shape.
                            pending_literals.push((right, node));
                            Ok(LocalType::LiteralVariable(left))
                        }
                    }
                }
            }
            // Composite elements (nested arrays, tuple elements) unify
            // leaf-wise through the same shape walk annotated composites
            // use: `[[1, 2], [3, 4]]` joins both element arrays leaf by
            // leaf, and a structural mismatch diagnoses inside the walk.
            (LocalType::Composite(_), LocalType::Composite(_)) => {
                self.unify_composite_element(element_type, join, node)?;
                Ok(join)
            }
            _ => Err(()),
        };
        // An anchor constrains every literal that was checked before it
        // arrived — in place, so later elements see the resolved types.
        if anchor.is_some() {
            if let Some(anchor) = anchor {
                let pending = std::mem::take(pending_literals);
                for (id, literal_node) in pending {
                    // Merged group members share one resolution: the
                    // direct comparison already resolved or reported the
                    // group it touched, so re-resolving it here would
                    // report the same mismatch twice (`[1, true]`).
                    if handled_group_root
                        .is_some_and(|root| self.literal_variable_group_root(id) == root)
                    {
                        continue;
                    }
                    self.resolve_pending_array_literal(id, literal_node, anchor)?;
                }
            }
        }
        return result;
    }

    /// A literal element that was checked before the array's anchor
    /// resolve against it now: resolution performs the usual range
    /// check, and a family mismatch reports the anchor on the expected
    /// side.
    fn resolve_pending_array_literal(
        &mut self,
        id: usize,
        node: HirId,
        anchor: ScalarType,
    ) -> Result<(), ()> {
        let already_resolved = self
            .literal_variables
            .get(id)
            .and_then(|variable| variable.resolved);
        match (anchor, already_resolved) {
            (ScalarType::Primitive(primitive), None) => {
                if self.resolve_literal_variable(id, primitive).is_err() {
                    let kind = self
                        .literal_variables
                        .get(id)
                        .map(|variable| variable.kind)
                        .unwrap_or(PrimitiveLiteralKind::Integer);
                    self.errors.push(PrimitiveBodyError {
                        node,
                        kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                            expected: anchor,
                            found: ScalarLiteralKind::Primitive(kind),
                        },
                    });
                }
            }
            (ScalarType::Primitive(primitive), Some(resolved)) if resolved != primitive => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: anchor,
                        found: ScalarType::Primitive(resolved),
                    },
                });
            }
            (ScalarType::Str, _) => {
                let kind = self
                    .literal_variables
                    .get(id)
                    .map(|variable| variable.kind)
                    .unwrap_or(PrimitiveLiteralKind::Integer);
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                        expected: anchor,
                        found: ScalarLiteralKind::Primitive(kind),
                    },
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// `let P = e else b` (spec 6.12.2): the minimal slice admits a
    /// single constructor pattern over a path scrutinee of the same
    /// enum — `let E.A(x) = e else { return 0 }`. The else block must
    /// diverge; payload bindings install permanently so following
    /// statements see them, and they stay invisible inside the else
    /// block because installation happens after it checks.
    fn check_let_else(
        &mut self,
        pat: &'hir Pat<'hir>,
        ty: Option<&'hir Ty<'hir>>,
        init: &'hir Expr<'hir>,
        else_block: &'hir Block<'hir>,
    ) -> Result<(), ()> {
        let PatKind::Ctor { args, .. } = pat.kind else {
            // Binding and wildcard patterns always match, so an
            // `else` clause on them is dead — the spec diagnoses
            // instead of rejecting the statement (spec 6.12.2).
            // Other non-constructor shapes (literals can be refutable)
            // still gate conservatively.
            // A `binding @ sub` pattern is only as refutable as its
            // subpattern — `n @ 0` fails for nonzero values — so
            // those gate rather than diagnose.
            if matches!(pat.kind, PatKind::Binding { sub: None, .. } | PatKind::Wild) {
                self.errors.push(PrimitiveBodyError {
                    node: pat.hir_id,
                    kind: PrimitiveBodyErrorKind::LetElseIrrefutable,
                });
                // Recover like a plain `let`: the binding exists on
                // every path, so uses after the statement resolve to
                // the initializer's type instead of cascading.
                if let PatKind::Binding {
                    mode: BindingMode::Value,
                    binding,
                    sub: None,
                    ..
                } = pat.kind
                {
                    let recovered = match init.kind {
                        ExprKind::Path(_) => self.check_local_path(init).ok(),
                        ExprKind::Call { .. } => self.check_direct_call(init).ok(),
                        _ => None,
                    };
                    if let Some(init_type) = recovered {
                        self.binding_nodes.insert(binding, pat.hir_id);
                        self.known_bindings.insert(binding, init_type);
                    }
                }
                return Ok(());
            }
            return Err(());
        };
        let Some(site) = self
            .input
            .enum_pattern_sites
            .and_then(|sites| sites.get(&pat.hir_id))
            .cloned()
        else {
            return Err(());
        };
        if site.variant == usize::MAX {
            return Err(());
        }
        // The scrutinee is a path to an enum local or a signed call
        // whose output types as the enum — `let E.A(x) = make()
        // else` checks the call exactly like any other position
        // through the shared direct-call walk.
        let enum_def = match init.kind {
            ExprKind::Path(_) => {
                let LocalType::Nominal(def) = self.check_local_path(init)? else {
                    return Err(());
                };
                def
            }
            ExprKind::Call { .. } => {
                let LocalType::Nominal(def) = self.check_direct_call(init)? else {
                    return Err(());
                };
                def
            }
            _ => return Err(()),
        };
        if enum_def != site.def {
            return Err(());
        }
        // A constructor over the only variant of its enum cannot
        // fail to match — the payload positions this kernel admits
        // are plain bindings, which never refuse either. The spec
        // diagnoses instead of rejecting (spec 6.12.2); payload
        // bindings still install so uses after the statement resolve.
        let single_variant = self
            .input
            .enum_variant_counts
            .and_then(|counts| counts.get(&site.def))
            .is_some_and(|count| *count == 1);
        if single_variant {
            self.errors.push(PrimitiveBodyError {
                node: pat.hir_id,
                kind: PrimitiveBodyErrorKind::LetElseIrrefutable,
            });
        }
        // An annotation must name the same enum — `let E.A(x): I32`
        // constrains the binding to a type the pattern can never
        // match. A mismatch should diagnose; until that diagnostic
        // lands the statement gates conservatively.
        if let Some(ty) = ty {
            let annotated = self
                .input
                .nominal_annotations
                .and_then(|annotations| annotations.get(&ty.hir_id))
                .copied();
            if annotated != Some(site.def) {
                return Err(());
            }
        }
        // Arity matches the match-arm rule; mismatches diagnose here
        // like they do there. Record-shaped patterns key fields by
        // name — arity does not apply; the scan validates the fields.
        let arg_count = args.map(|args| args.len()).unwrap_or(0);
        if site.record.is_none() && arg_count != site.payload.len() {
            self.errors.push(PrimitiveBodyError {
                node: pat.hir_id,
                kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                    expected: site.payload.len(),
                    found: arg_count,
                },
            });
        }
        // The else block must diverge (type `Never`): a `return`
        // statement or tail does it, with the return value checked
        // through the shared path. Non-diverging blocks should
        // diagnose `LET_ELSE_NOT_DIVERGING`; that diagnostic is a
        // later slice, so they gate conservatively.
        if else_block.safety != Safety::Safe {
            return Err(());
        }
        let mut diverges = false;
        let mut direct_returns: std::collections::HashSet<HirId> = std::collections::HashSet::new();
        for stmt in else_block.stmts {
            // Projection bases inside return values validate before
            // the statements check: a constructor base with mismatched
            // fields (`return N(v: true).v`) must not pass silently
            // through the projection leaf type the scan indexes. The
            // value expression validates directly — the shallow node
            // collection does not descend into the `return` wrapper.
            if let StmtKind::Expr(expression) = stmt.kind {
                if let ExprKind::Return(Some(value)) = expression.kind {
                    self.validate_projection_bases_in(value)?;
                }
                if let ExprKind::Return(_) = expression.kind {
                    direct_returns.insert(expression.hir_id);
                }
            }
            self.check_stmt(stmt)?;
            if let StmtKind::Expr(expression) = stmt.kind {
                if let ExprKind::Return(_) = expression.kind {
                    diverges = true;
                }
            }
        }
        if let Some(tail) = else_block.tail {
            if let ExprKind::Return(value) = tail.kind {
                if let Some(value) = value {
                    self.validate_projection_bases_in(value)?;
                }
                self.check_return(tail.hir_id, value)?;
                diverges = true;
                direct_returns.insert(tail.hir_id);
            }
        }
        // Returns nested in plain blocks diverge exactly like direct
        // ones, so their values must check the same way — `else {
        // { return true } }` in an `I32` function is a type error,
        // not a pass. The walk covers every nested position; direct
        // returns already checked above are skipped so their
        // diagnostics do not duplicate.
        let mut nested_returns: Vec<(HirId, Option<&sai_hir::expressions::Expr<'_>>)> = Vec::new();
        visit_block_exprs(else_block, &mut |expression| {
            if let ExprKind::Return(value) = expression.kind {
                if !direct_returns.contains(&expression.hir_id) {
                    nested_returns.push((expression.hir_id, value));
                }
            }
        });
        for (hir_id, value) in nested_returns {
            if let Some(value) = value {
                self.validate_projection_bases_in(value)?;
            }
            self.check_return(hir_id, value)?;
        }
        if !diverges {
            // Walk the whole tree — including let initializers —
            // before concluding. Control-flow expressions (`if`,
            // `loop`, `match`) make divergence undecidable for this
            // scan: an `if` whose branches all `return` diverges, a
            // `loop` without `break` diverges, and neither is modeled
            // here. Rather than risk a wrong diagnostic on valid
            // code, any control flow in the block gates conservatively.
            // Without control flow, a `return`/`break`/`continue`
            // leaf nested in plain blocks still diverges.
            let mut has_control_flow = false;
            let mut has_diverging_leaf = false;
            visit_block_exprs(else_block, &mut |expression| match expression.kind {
                ExprKind::If { .. } | ExprKind::Loop { .. } | ExprKind::Match { .. } => {
                    has_control_flow = true;
                }
                ExprKind::Return(_) | ExprKind::Break { .. } | ExprKind::Continue { .. } => {
                    has_diverging_leaf = true;
                }
                _ => {}
            });
            // A nested `let`-`else` diverts conditionally — its inner
            // `return` only runs when the inner pattern fails — so it
            // must not count as this block's divergence, at any
            // transparent depth. Nested block statements are not
            // checked through `check_stmt` at all, so a nested block
            // may only contain returns and recursively clean blocks —
            // anything else (a `let` whose initializer never checks,
            // a bare expression statement) gates rather than passing
            // unchecked.
            fn nested_block_clean(block: &sai_hir::expressions::Block<'_>) -> bool {
                for stmt in block.stmts {
                    match stmt.kind {
                        StmtKind::Let { els: Some(_), .. } => return false,
                        StmtKind::Expr(expression) => match expression.kind {
                            ExprKind::Return(_) => {}
                            ExprKind::Block(inner) => {
                                if !nested_block_clean(inner) {
                                    return false;
                                }
                            }
                            _ => return false,
                        },
                        _ => return false,
                    }
                }
                match block.tail {
                    None => true,
                    Some(tail) => match tail.kind {
                        ExprKind::Return(_) => true,
                        ExprKind::Block(inner) => nested_block_clean(inner),
                        _ => false,
                    },
                }
            }
            let mut has_nested_let_else = false;
            let mut has_unclean_nested_block = false;
            fn scan_transparent(
                expression: &sai_hir::expressions::Expr<'_>,
                has_nested_let_else: &mut bool,
                has_unclean_nested_block: &mut bool,
            ) {
                let ExprKind::Block(block) = expression.kind else {
                    return;
                };
                for stmt in block.stmts {
                    if matches!(stmt.kind, StmtKind::Let { els: Some(_), .. }) {
                        *has_nested_let_else = true;
                    }
                    if let StmtKind::Expr(inner) = stmt.kind {
                        scan_transparent(inner, has_nested_let_else, has_unclean_nested_block);
                    }
                }
                if let Some(tail) = block.tail {
                    scan_transparent(tail, has_nested_let_else, has_unclean_nested_block);
                }
                if !nested_block_clean(block) {
                    *has_unclean_nested_block = true;
                }
            }
            for stmt in else_block.stmts {
                if matches!(stmt.kind, StmtKind::Let { els: Some(_), .. }) {
                    has_nested_let_else = true;
                }
                if let StmtKind::Expr(expression) = stmt.kind {
                    scan_transparent(
                        expression,
                        &mut has_nested_let_else,
                        &mut has_unclean_nested_block,
                    );
                }
            }
            if let Some(tail) = else_block.tail {
                scan_transparent(
                    tail,
                    &mut has_nested_let_else,
                    &mut has_unclean_nested_block,
                );
            }
            if has_control_flow || has_nested_let_else || has_unclean_nested_block {
                return Err(());
            }
            if !has_diverging_leaf {
                // Anchored at the pattern: the else block's own node
                // is not reachable through the driver's span search,
                // and an unreachable node would gate the whole body.
                self.errors.push(PrimitiveBodyError {
                    node: pat.hir_id,
                    kind: PrimitiveBodyErrorKind::LetElseNotDiverging,
                });
            }
        }
        // Payload bindings install permanently — the pattern matched
        // on the path where execution continues.
        if let Some(args) = args {
            for (index, arg) in args.iter().enumerate() {
                let Some(payload_type) = Self::pattern_payload_leaf(&site, index, arg) else {
                    // Record-site args whose field name is unknown were
                    // diagnosed by the scan — install the binding as
                    // error so the continuing body checks cleanly.
                    if site.record.is_some() {
                        if let PatKind::Binding {
                            mode: BindingMode::Value,
                            binding,
                            sub: None,
                            ..
                        } = arg.pat.kind
                        {
                            self.binding_nodes.insert(binding, arg.pat.hir_id);
                            self.known_bindings.insert(binding, LocalType::Error(None));
                        }
                    }
                    continue;
                };
                let PatKind::Binding {
                    mode: BindingMode::Value,
                    binding,
                    sub: None,
                    ..
                } = arg.pat.kind
                else {
                    return Err(());
                };
                let local_type = match payload_type {
                    ConstructorFieldType::Primitive(primitive) => LocalType::Concrete(primitive),
                    ConstructorFieldType::Str => LocalType::Str,
                    ConstructorFieldType::Record(def) => LocalType::Nominal(def),
                    ConstructorFieldType::Array { .. }
                    | ConstructorFieldType::Tuple(_)
                    | ConstructorFieldType::Unit => {
                        return Err(());
                    }
                };
                self.binding_nodes.insert(binding, arg.pat.hir_id);
                self.known_bindings.insert(binding, local_type);
            }
        }
        Ok(())
    }

    fn check_initializer_value(
        &mut self,
        init: &Expr<'hir>,
        annotation: Option<PrimTy>,
    ) -> Result<InitializerCheck, ()> {
        let mut deferred_neg_result = false;
        let mut deferred_bitnot_result = false;
        if let Some(local_type) = self.const_path_local_type(init) {
            // A const initializer (`let x = LIMIT`, `let x = helper2.LIMIT`)
            // binds its declared type and still unifies with the
            // annotation — `let b: Bool = LIMIT` reports TypeMismatch.
            // On a mismatch the binding takes the annotation so the
            // error stays at the initializer instead of echoing at
            // every later use.
            self.record_expression_type(init.hir_id, local_type);
            let local_type = if let Some(expected) = annotation {
                self.check_annotated_path(local_type, expected, init.hir_id)?;
                LocalType::Concrete(expected)
            } else {
                local_type
            };
            return Ok(InitializerCheck {
                local_type,
                deferred_neg_result,
                deferred_bitnot_result,
            });
        }
        let local_type = if self.expression_has_unknown_field_error(init) {
            self.check_error_tainted_expression(init)?;
            if let Some(id) = self.error_tainted_literal_variable(init) {
                if let Some(expected) = annotation {
                    self.check_annotated_path(
                        LocalType::LiteralVariable(id),
                        expected,
                        init.hir_id,
                    )?;
                    LocalType::Error(Some(expected))
                } else {
                    LocalType::ErrorLiteralVariable(id)
                }
            } else {
                // A literal variable produced for a clean operand tree —
                // `(256 + 1) << self.missing` — resolves through the
                // annotation exactly like the primary checker resolves
                // the desugared operand's variable, so out-of-range
                // literals still report instead of hiding behind the
                // field error.
                if let (Some(expected), ExprKind::Binary(operator, left, _)) =
                    (annotation, init.kind)
                {
                    if matches!(
                        operator,
                        BinOp::Add
                            | BinOp::Sub
                            | BinOp::Mul
                            | BinOp::Div
                            | BinOp::Rem
                            | BinOp::WrapAdd
                            | BinOp::WrapSub
                            | BinOp::WrapMul
                            | BinOp::BitAnd
                            | BinOp::BitOr
                            | BinOp::BitXor
                            | BinOp::Shl
                            | BinOp::Shr
                    ) && !self.expression_has_unknown_field_error(left)
                    {
                        if let Some(id) = self.unresolved_integer_literal_variable(left) {
                            if literal_family_accepts(PrimitiveLiteralKind::Integer, expected) {
                                self.resolve_literal_variable(id, expected)?;
                            } else {
                                // `let x: Byte = (1 + 2) << self.missing`
                                // reports the annotation mismatch like the
                                // primary checker instead of gating the
                                // whole body behind the field error.
                                self.errors.push(PrimitiveBodyError {
                                    node: init.hir_id,
                                    kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                                        expected,
                                        found: PrimitiveLiteralKind::Integer,
                                    },
                                });
                            }
                        }
                    }
                }
                let found = self.known_error_tainted_result_type(init);
                if let (Some(expected), Some(found)) = (annotation, found) {
                    if expected != found {
                        self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                        });
                    }
                }
                LocalType::Error(annotation.or(found))
            }
        } else {
            match init.kind {
                // Tuple and array literals in initializer positions build
                // composite locals (spec 6.3.1): every element sits in an
                // inference position, so elements check through the same
                // initializer path and keep their literal variables.
                // Annotated composite coercions and composite element uses
                // are later slices and stay gated.
                ExprKind::Tuple(elements) => {
                    if elements.is_empty() {
                        return Err(());
                    }
                    if let Some(expected) = annotation {
                        // The mismatch is certain, but the elements still
                        // check in inference positions so their own errors
                        // (`[x, 300]` at `x: U8`) surface alongside it.
                        for element in elements.iter() {
                            // Recovery only: an unsupported element shape
                            // must not abort the body — the mismatch is
                            // certain regardless of the elements.
                            let _ = self.check_initializer_value(element, None);
                        }
                        self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::CompositeLiteralAgainstPrimitive {
                                expected,
                                tuple: true,
                            },
                        });
                        return Ok(InitializerCheck {
                            local_type: LocalType::Error(Some(expected)),
                            deferred_neg_result: false,
                            deferred_bitnot_result: false,
                        });
                    }
                    let mut element_types = Vec::with_capacity(elements.len());
                    for element in elements.iter() {
                        element_types.push(self.check_initializer_value(element, None)?.local_type);
                    }
                    let index = self.composite_types.len();
                    self.composite_types
                        .push(CompositeType::Tuple(element_types));
                    LocalType::Composite(index)
                }
                ExprKind::Array(elements) => {
                    if elements.is_empty() {
                        return Err(());
                    }
                    if let Some(expected) = annotation {
                        // The array unification still runs: cross-element
                        // errors (`[x, 300]` at `x: U8` range-checking the
                        // literal against the anchor) surface alongside
                        // the certain mismatch.
                        let _ = self.check_array_literal_elements(elements);
                        self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::CompositeLiteralAgainstPrimitive {
                                expected,
                                tuple: false,
                            },
                        });
                        return Ok(InitializerCheck {
                            local_type: LocalType::Error(Some(expected)),
                            deferred_neg_result: false,
                            deferred_bitnot_result: false,
                        });
                    }
                    let elem = self.check_array_literal_elements(elements)?;
                    let index = self.composite_types.len();
                    self.composite_types.push(CompositeType::Array {
                        elem,
                        len: elements.len(),
                    });
                    LocalType::Composite(index)
                }
                // Tuple field projections and built-in indexing read
                // through composite locals (spec 6.6.2, 6.7.1): the base
                // must be a composite built by this body — scalar bases
                // and trait-based indexing stay gated.
                ExprKind::TupleField { base, index } => {
                    let projected = self.check_tuple_field_projection(base, index, init.hir_id)?;
                    if let Some(expected) = annotation {
                        self.check_annotated_path(projected, expected, init.hir_id)?;
                        LocalType::Concrete(expected)
                    } else {
                        projected
                    }
                }
                ExprKind::Index(base, index) => {
                    let element = self.check_builtin_index(base, index)?;
                    if let Some(expected) = annotation {
                        self.check_annotated_path(element, expected, init.hir_id)?;
                        LocalType::Concrete(expected)
                    } else {
                        element
                    }
                }
                ExprKind::FormatString(_) => {
                    self.check_format_string(init)?;
                    if let Some(expected) = annotation {
                        self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                expected: ScalarType::Primitive(expected),
                                found: ScalarType::Str,
                            },
                        });
                        LocalType::Concrete(expected)
                    } else {
                        LocalType::Str
                    }
                }
                ExprKind::Lit(Lit::Str(_)) => {
                    // A `Str` literal is a concrete `Str` value — never a
                    // literal variable. An annotated primitive coercion
                    // site reports the `Str` mismatch like the checker.
                    self.record_expression_type(init.hir_id, LocalType::Str);
                    if let Some(expected) = annotation {
                        self.errors.push(PrimitiveBodyError {
                            node: init.hir_id,
                            kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                                expected: ScalarType::Primitive(expected),
                                found: ScalarType::Str,
                            },
                        });
                        LocalType::Concrete(expected)
                    } else {
                        LocalType::Str
                    }
                }
                ExprKind::Lit(literal) => {
                    let Some(found) = primitive_literal_kind(literal) else {
                        return Err(());
                    };
                    if let Some(expected) = annotation {
                        self.check_annotated_literal(expected, literal, found, init.hir_id);
                        LocalType::Concrete(expected)
                    } else {
                        self.local_type_for_unannotated_literal(literal, found, init.hir_id)
                    }
                }
                ExprKind::Path(_) => {
                    // A keyed bare `None` against a primitive annotation
                    // types as its enum's nominal identity exactly like
                    // the qualified spelling, so the comparison diagnoses
                    // the mismatch instead of gating. Unannotated binding
                    // keeps gating — inferring the nominal instantiation
                    // is the unannotated-construction slice's own work.
                    let keyed_variant = annotation.is_some()
                        && self
                            .input
                            .enum_unit_variant_sites
                            .is_some_and(|sites| sites.contains_key(&init.hir_id));
                    let source_type = if keyed_variant {
                        LocalType::Nominal(
                            *self
                                .input
                                .enum_unit_variant_sites
                                .and_then(|sites| sites.get(&init.hir_id))
                                .expect("keyed variant checked above"),
                        )
                    } else {
                        self.check_local_path(init)?
                    };
                    if let Some(expected) = annotation {
                        self.check_annotated_path(source_type, expected, init.hir_id)?;
                        LocalType::Concrete(expected)
                    } else {
                        source_type
                    }
                }
                // Annotated `if`/`match` initializers check each branch/arm
                // body against the annotation through the shared
                // expected-type path. Unannotated forms join the branch/arm
                // literal tails as sites of one shared literal variable —
                // the `var x = 1; x = 2` join — so the local resolves later
                // through the usual tail/annotation path.
                ExprKind::If { cond, then, els } => match annotation {
                    Some(expected) => {
                        self.check_if_tail(cond, then, els, expected)?;
                        LocalType::Concrete(expected)
                    }
                    // `let s = if c { "a" } else { "b" }` binds a `Str`
                    // local; other shapes join the literal group.
                    None if self.str_shaped_initializer(init) => {
                        self.check_str_annotated_initializer(init)?
                    }
                    None => {
                        if let Some(def) = self
                            .input
                            .nominal_inferred_inits
                            .and_then(|inits| inits.get(&init.hir_id))
                            .copied()
                        {
                            // `let n = if c { N(..) } else { N(..) }` —
                            // the driver inferred the record type from
                            // the scan; each branch verifies against it
                            // like an annotated `let` does.
                            self.check_if_nominal_tail(cond, then, els, def)?;
                            LocalType::Nominal(def)
                        } else {
                            self.check_literal_join_if(cond, then, els)?
                        }
                    }
                },
                ExprKind::Match {
                    scrutinee,
                    arms,
                    source,
                } => match annotation {
                    Some(expected) => {
                        self.check_match_tail(
                            scrutinee,
                            arms,
                            source,
                            LocalType::Concrete(expected),
                        )?;
                        LocalType::Concrete(expected)
                    }
                    // `let s = match c { true => "a", _ => "b" }` binds
                    // a `Str` local; other shapes join the literal group.
                    None if self.str_shaped_initializer(init) => {
                        self.check_str_annotated_initializer(init)?
                    }
                    None => {
                        if let Some(def) = self
                            .input
                            .nominal_inferred_inits
                            .and_then(|inits| inits.get(&init.hir_id))
                            .copied()
                        {
                            self.check_match_tail(
                                scrutinee,
                                arms,
                                source,
                                LocalType::Nominal(def),
                            )?;
                            LocalType::Nominal(def)
                        } else {
                            self.check_literal_join_match(scrutinee, arms, source)?
                        }
                    }
                },
                // A `loop` initializer binds `τ = β`: with an annotation
                // `β` is the annotation and each `break v` checks against
                // it; without one `β` is fresh and the local joins `β`'s
                // literal group. `while`/`for` always type `()` and a
                // bare-only `loop` unifies `β` with `()` — neither can
                // bind a primitive local.
                ExprKind::Loop {
                    body,
                    label,
                    source,
                } => {
                    if source != LoopSource::Loop {
                        return Err(());
                    }
                    match annotation {
                        Some(expected) => {
                            self.check_loop_value(
                                init.hir_id,
                                body,
                                label,
                                LoopBreakState::Concrete(expected),
                            )?;
                            LocalType::Concrete(expected)
                        }
                        None => {
                            match self.check_loop_value(
                                init.hir_id,
                                body,
                                label,
                                LoopBreakState::Unfixed,
                            )? {
                                LoopBreakState::Concrete(found) => LocalType::Concrete(found),
                                LoopBreakState::Composite(composite) => {
                                    LocalType::Composite(composite)
                                }
                                LoopBreakState::LiteralVariable(id) => {
                                    match self.literal_variable_group_type(id) {
                                        Some(found) => LocalType::Concrete(found),
                                        None => LocalType::LiteralVariable(id),
                                    }
                                }
                                LoopBreakState::Str => LocalType::Str,
                                LoopBreakState::Unfixed | LoopBreakState::Bare => return Err(()),
                            }
                        }
                    }
                }
                ExprKind::Field { .. } => {
                    let source_type = if let Some(field_type) = self
                        .input
                        .self_field_projections
                        .and_then(|fields| fields.get(&init.hir_id))
                        .copied()
                    {
                        LocalType::Concrete(field_type)
                    } else if let Some(def) = self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&init.hir_id))
                    {
                        LocalType::Nominal(*def)
                    } else if let Some(def) = self
                        .input
                        .nominal_field_projections
                        .and_then(|fields| fields.get(&init.hir_id))
                    {
                        // `b.color` reads an enum/record-typed record
                        // field as its nominal identity (spec 6.7.1).
                        self.record_expression_type(init.hir_id, LocalType::Nominal(*def));
                        LocalType::Nominal(*def)
                    } else if let Some((elem, len)) = self
                        .input
                        .array_field_projections
                        .and_then(|fields| fields.get(&init.hir_id))
                        .cloned()
                    {
                        let elem_type = self.intern_constructor_leaf(&elem);
                        let index = self.composite_types.len();
                        self.composite_types.push(CompositeType::Array {
                            elem: elem_type,
                            len,
                        });
                        let array_type = LocalType::Composite(index);
                        self.record_expression_type(init.hir_id, array_type);
                        array_type
                    } else if let Some(elements) = self
                        .input
                        .tuple_field_projections
                        .and_then(|fields| fields.get(&init.hir_id))
                    {
                        // `r.pair` reads a tuple-typed record field as
                        // the composite tuple its element leaves spell —
                        // `r.pair.0` then indexes it through the usual
                        // tuple projection machinery.
                        let element_types = elements
                            .iter()
                            .map(|element| self.intern_constructor_leaf(element))
                            .collect::<Vec<_>>();
                        let index = self.composite_types.len();
                        self.composite_types
                            .push(CompositeType::Tuple(element_types));
                        let tuple_type = LocalType::Composite(index);
                        self.record_expression_type(init.hir_id, tuple_type);
                        tuple_type
                    } else {
                        match self
                            .input
                            .str_self_field_projections
                            .and_then(|fields| fields.get(&init.hir_id))
                            .copied()
                        {
                            Some("`Str`") => LocalType::Str,
                            _ => return Err(()),
                        }
                    };
                    if let Some(expected) = annotation {
                        self.check_annotated_path(source_type, expected, init.hir_id)?;
                        LocalType::Concrete(expected)
                    } else {
                        source_type
                    }
                }
                ExprKind::Call { .. } => {
                    let call_type = self.check_direct_call(init)?;
                    if let Some(expected) = annotation {
                        self.check_annotated_path(call_type, expected, init.hir_id)?;
                        LocalType::Concrete(expected)
                    } else {
                        call_type
                    }
                }
                ExprKind::Binary(operator, left, right) => {
                    if matches!(
                        operator,
                        BinOp::Add
                            | BinOp::Sub
                            | BinOp::Mul
                            | BinOp::Div
                            | BinOp::Rem
                            | BinOp::WrapAdd
                            | BinOp::WrapSub
                            | BinOp::WrapMul
                    ) {
                        let result = self.check_arithmetic(operator, left, right, init.hir_id)?;
                        if let Some(expected) = annotation {
                            self.check_annotated_path(result, expected, init.hir_id)?;
                            // The annotation determines the local's recovered
                            // type after the coercion-site mismatch, as it does
                            // for the existing annotated path initializer.
                            LocalType::Concrete(expected)
                        } else {
                            result
                        }
                    } else if matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor) {
                        let result = self.check_bitwise(operator, left, right, init.hir_id)?;
                        if let Some(expected) = annotation {
                            self.check_annotated_path(result, expected, init.hir_id)?;
                            LocalType::Concrete(expected)
                        } else {
                            result
                        }
                    } else if matches!(operator, BinOp::Shl | BinOp::Shr) {
                        let result = self.check_shift(operator, left, right, init.hir_id, true)?;
                        if let Some(expected) = annotation {
                            self.check_annotated_path(result, expected, init.hir_id)?;
                            LocalType::Concrete(expected)
                        } else {
                            result
                        }
                    } else {
                        let result = match operator {
                            BinOp::And | BinOp::Or => self.check_logical(operator, left, right)?,
                            _ => self.check_comparison(operator, left, right)?,
                        };
                        if let Some(expected) = annotation {
                            if expected != PrimTy::Bool {
                                self.errors.push(PrimitiveBodyError {
                                    node: init.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                                        expected,
                                        found: PrimTy::Bool,
                                    },
                                });
                            }
                        }
                        result
                    }
                }
                ExprKind::Unary(UnOp::Not, operand) => {
                    // `let x = not e` admits operand-position logical shapes
                    // (path, `Bool` literal, `not`, `and`/`or`, comparison) —
                    // the same admission `if` conditions use for `not e`.
                    let operand_type = self.check_logical_operand(operand)?;
                    self.check_logical_operand_type(operand, operand_type)?;
                    if let Some(expected) = annotation {
                        if expected != PrimTy::Bool {
                            self.errors.push(PrimitiveBodyError {
                                node: init.hir_id,
                                kind: PrimitiveBodyErrorKind::TypeMismatch {
                                    expected,
                                    found: PrimTy::Bool,
                                },
                            });
                        }
                    }
                    LocalType::Concrete(PrimTy::Bool)
                }
                ExprKind::Unary(UnOp::Neg, operand) => {
                    let (result, is_deferred_neg_result) =
                        self.check_local_initializer_neg_path(operand, init.hir_id)?;
                    deferred_neg_result = is_deferred_neg_result;
                    if let Some(expected) = annotation {
                        self.check_annotated_path(result, expected, init.hir_id)?;
                        LocalType::Concrete(expected)
                    } else {
                        result
                    }
                }
                ExprKind::Unary(UnOp::BitNot, operand) => {
                    if let ExprKind::Lit(literal) = operand.kind {
                        match primitive_literal_kind(literal) {
                            Some(PrimitiveLiteralKind::Integer) => {
                                if let Some(expected) = annotation {
                                    self.check_annotated_literal(
                                        expected,
                                        literal,
                                        PrimitiveLiteralKind::Integer,
                                        operand.hir_id,
                                    );
                                    LocalType::Concrete(expected)
                                } else {
                                    self.local_type_for_unannotated_literal(
                                        literal,
                                        PrimitiveLiteralKind::Integer,
                                        operand.hir_id,
                                    )
                                }
                            }
                            Some(PrimitiveLiteralKind::Byte) => {
                                self.record_expression_type(
                                    operand.hir_id,
                                    LocalType::Concrete(PrimTy::Byte),
                                );
                                if let Some(expected) = annotation {
                                    if expected != PrimTy::Byte {
                                        self.errors.push(PrimitiveBodyError {
                                            node: init.hir_id,
                                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                                expected,
                                                found: PrimTy::Byte,
                                            },
                                        });
                                    }
                                    LocalType::Concrete(expected)
                                } else {
                                    LocalType::Concrete(PrimTy::Byte)
                                }
                            }
                            _ => return Err(()),
                        }
                    } else {
                        let (local_type, is_deferred_bitnot_result) =
                            self.check_local_initializer_bitwise_not_path(operand, init.hir_id)?;
                        deferred_bitnot_result = is_deferred_bitnot_result;
                        if let Some(expected) = annotation {
                            self.check_annotated_path(local_type, expected, init.hir_id)?;
                            LocalType::Concrete(expected)
                        } else {
                            local_type
                        }
                    }
                }
                // A `{ ...; e }` block in initializer position checks its
                // statements in scope and its tail like the initializer
                // itself: the annotation (or the unannotated literal
                // machinery) applies to the tail expression directly.
                ExprKind::Block(block) => {
                    if block.safety != Safety::Safe {
                        return Err(());
                    }
                    let Some(inner_tail) = block.tail else {
                        return Err(());
                    };
                    for stmt in block.stmts {
                        self.check_stmt(stmt)?;
                    }
                    let inner = self.check_initializer_value(inner_tail, annotation)?;
                    deferred_neg_result = inner.deferred_neg_result;
                    deferred_bitnot_result = inner.deferred_bitnot_result;
                    inner.local_type
                }
                _ => return Err(()),
            }
        };
        Ok(InitializerCheck {
            local_type,
            deferred_neg_result,
            deferred_bitnot_result,
        })
    }

    fn check_if_tail(
        &mut self,
        condition: &'hir Expr<'hir>,
        then: &'hir Block<'hir>,
        els: Option<&'hir Expr<'hir>>,
        expected: PrimTy,
    ) -> Result<LocalType, ()> {
        let Some(els) = els else {
            return Err(());
        };
        self.check_if_condition(condition)?;
        self.check_if_branch(then, expected)?;
        match els.kind {
            ExprKind::Block(block) => {
                self.check_if_branch(block, expected)?;
                self.record_expression_type(els.hir_id, LocalType::Concrete(expected));
            }
            ExprKind::If { .. } => {
                self.check_expr_expected(els, expected)?;
            }
            _ => return Err(()),
        }
        Ok(LocalType::Concrete(expected))
    }

    // Empty `if` branches are checked tail-first through `check_expr` rather
    // than `check_block`'s empty-statement gate, which deliberately excludes
    // plain `Path` tails (flat path tails belong to the direct-parameter
    // slice). Statement-bearing branches reuse `check_block` directly so
    // their `let` bindings follow the same boundary as the outer block.
    fn check_if_branch(&mut self, block: &'hir Block<'hir>, expected: PrimTy) -> Result<(), ()> {
        if block.stmts.is_empty() {
            if block.safety != Safety::Safe {
                return Err(());
            }
            let Some(tail) = block.tail else {
                return Err(());
            };
            self.check_expr_expected(tail, expected)
        } else {
            self.check_block_expected(block, expected)
        }
    }

    /// `match` tails admit a concrete preceding-path scrutinee and literal,
    /// wildcard, or plain `binding` patterns, with a required catch-all arm —
    /// the bounded exhaustiveness rule of this slice, since every admitted
    /// match is then trivially exhaustive (§6.22). Guards, or/range/compound
    /// patterns, arms after the catch-all (unreachable, warning-gated), and
    /// non-`match` desugarings (`if let`, loops) stay outside. Arm bodies
    /// unify with the return type through `check_expr`, like `if` branches.
    /// `match c` where `c` types as a nominal enum: unit and tuple
    /// variant patterns resolve through the driver's pattern-site table,
    /// positional payload bindings install per arm, and exhaustiveness
    /// requires every declared variant or a catch-all (spec 6.22).
    fn check_enum_match_tail(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        enum_def: sai_hir::DefId,
        expected: LocalType,
    ) -> Result<LocalType, ()> {
        self.check_enum_match_arms(scrutinee, arms, enum_def, EnumMatchMode::Expected(expected))?;
        Ok(expected)
    }

    /// Shared arm loop for enum matches: `unit` selects statement-style
    /// arm bodies (unit tails and statement positions) over expected-type
    /// bodies (primitive return tails).
    /// The enum a match scrutinee values: either a path naming an
    /// enum-typed local, or a unit-variant construction like `E.B` — a
    /// field-shaped expression the scan keyed as a unit construction
    /// site.
    fn enum_scrutinee_def(&mut self, scrutinee: &'hir Expr<'hir>) -> Option<sai_hir::DefId> {
        if matches!(scrutinee.kind, ExprKind::Path(_))
            && let Ok(LocalType::Nominal(def)) = self.check_local_path(scrutinee)
        {
            return Some(def);
        }
        if let ExprKind::Index(base, index) = scrutinee.kind {
            if let Ok(LocalType::Nominal(def)) = self.check_builtin_index(base, index) {
                self.record_expression_type(scrutinee.hir_id, LocalType::Nominal(def));
                return Some(def);
            }
        }
        if matches!(scrutinee.kind, ExprKind::Field { .. })
            && let Some(def) = self
                .input
                .enum_unit_variant_sites
                .and_then(|sites| sites.get(&scrutinee.hir_id))
        {
            self.record_expression_type(scrutinee.hir_id, LocalType::Nominal(*def));
            return Some(*def);
        }
        // `match b.color { .. }` — an enum-typed record field
        // projection scrutinizes exactly like the let-mediated shape:
        // the driver scan already keys the projection's nominal
        // identity, so the field arm resolves it here rather than
        // gating the direct-projection spelling.
        if matches!(scrutinee.kind, ExprKind::Field { .. })
            && let Some(def) = self
                .input
                .nominal_field_projections
                .and_then(|fields| fields.get(&scrutinee.hir_id))
        {
            self.record_expression_type(scrutinee.hir_id, LocalType::Nominal(*def));
            return Some(*def);
        }
        None
    }

    fn check_enum_match_arms(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        enum_def: sai_hir::DefId,
        mode: EnumMatchMode,
    ) -> Result<Option<LocalType>, ()> {
        let expected = match mode {
            EnumMatchMode::Expected(expected) => expected,
            _ => LocalType::Error(None),
        };
        let mut joined: Option<LocalType> = None;
        let mut catch_all = false;
        let mut covered: std::collections::HashSet<usize> = std::collections::HashSet::new();
        // Boolean literal payload positions can exhaust their type:
        // `[seen false, seen true]` per variant index, marked only for
        // unguarded arms whose remaining payload positions all cover.
        let mut bool_lit_marks: std::collections::HashMap<(usize, usize), [bool; 2]> =
            std::collections::HashMap::new();
        for arm in arms {
            let mut installed: Vec<(BindingId, Option<LocalType>)> = Vec::new();
            // A synthesized `_` arm — the `if let`/`while let` desugar's
            // fallback — is never diagnosed: an irrefutable user pattern
            // would otherwise report on code the user did not write
            // (spec 6.14.2 warns on the condition pattern instead, a
            // separate slice).
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                let validation = if matches!(arm.pat.kind, PatKind::Or(_)) {
                    // Or-patterns validate every constructor alternative —
                    // one unsupported alternative must not stop the rest —
                    // and binding types must agree across alternatives
                    // exactly like the reachable path (a disagreement is
                    // spec-invalid, not merely unsupported).
                    let PatKind::Or(alternatives) = arm.pat.kind else {
                        unreachable!()
                    };
                    let mut first_error = None;
                    let mut binding_map: Option<
                        std::collections::HashMap<sai_hir::BindingId, ConstructorFieldType>,
                    > = None;
                    let mut consistent = true;
                    for alternative in alternatives {
                        match self.validate_unreachable_enum_ctor_pattern(
                            alternative,
                            enum_def,
                            &mut installed,
                        ) {
                            Ok(bindings) => {
                                let alt_map: std::collections::HashMap<
                                    sai_hir::BindingId,
                                    ConstructorFieldType,
                                > = bindings.iter().cloned().collect();
                                match &binding_map {
                                    None => binding_map = Some(alt_map),
                                    Some(expected_map) if *expected_map == alt_map => {}
                                    Some(_) => consistent = false,
                                }
                            }
                            Err(()) => {
                                if first_error.is_none() {
                                    first_error = Some(());
                                }
                            }
                        }
                    }
                    if !consistent {
                        // Binding-type disagreement across alternatives is
                        // `OR_PATTERN_BINDING_MISMATCH` — diagnose it like
                        // the reachable path instead of aborting, so the
                        // sibling literal diagnostics already collected
                        // survive and the arm body still checks.
                        self.errors.push(PrimitiveBodyError {
                            node: arm.pat.hir_id,
                            kind: PrimitiveBodyErrorKind::OrPatternBindingTypeMismatch,
                        });
                    }
                    if first_error.is_some() {
                        Err(())
                    } else {
                        Ok(())
                    }
                } else if matches!(arm.pat.kind, PatKind::Ctor { .. }) {
                    self.validate_unreachable_enum_ctor_pattern(arm.pat, enum_def, &mut installed)
                        .map(|_| ())
                } else {
                    self.install_enum_arm_bindings(arm, enum_def, &mut installed)
                };
                // Valid-but-unsupported shapes must not hard-fail over an
                // arm that never executes; shapes that can never match an
                // enum scrutinee stay gated like reachable position.
                if validation.is_err()
                    && matches!(
                        arm.pat.kind,
                        PatKind::Tuple(_) | PatKind::ImplicitMember { .. }
                    )
                {
                    validation?;
                }
                let body_result = arm
                    .guard
                    .map(|guard| self.check_if_condition(guard))
                    .unwrap_or(Ok(()))
                    .and_then(|_| {
                        self.check_enum_match_arm_body(arm.body, mode, expected, &mut joined)
                    });
                self.restore_installed_bindings(&mut installed);
                body_result?;
                continue;
            }
            match arm.pat.kind {
                PatKind::Wild => {
                    if arm.guard.is_none() {
                        catch_all = true;
                    }
                }
                PatKind::Binding {
                    mode: BindingMode::Value,
                    binding,
                    sub: None,
                    ..
                } => {
                    if arm.guard.is_none() {
                        catch_all = true;
                    }
                    installed.push((
                        binding,
                        self.known_bindings
                            .insert(binding, LocalType::Nominal(enum_def)),
                    ));
                }
                PatKind::Or(alternatives) => {
                    // `Color.Red | Color.Green` and `E.A(_) | E.B(_)` —
                    // constructor alternatives merge their coverage. Payload
                    // bindings must agree across every alternative; literal
                    // constraints narrow the coverage their alternative can
                    // contribute.
                    if alternatives.is_empty() {
                        return Err(());
                    }
                    let mut arm_variants: std::collections::HashSet<usize> =
                        std::collections::HashSet::new();
                    let mut or_binding_map: Option<
                        std::collections::HashMap<sai_hir::BindingId, ConstructorFieldType>,
                    > = None;
                    // Once a disagreement is diagnosed the bindings are
                    // meaningless, but coverage must keep aggregating —
                    // skipping the remaining alternatives would report a
                    // spurious NON_EXHAUSTIVE_MATCH on a match that does
                    // spell out every variant.
                    let mut bindings_inconsistent = false;
                    for alternative in alternatives {
                        let PatKind::Ctor { args, has_rest, .. } = alternative.kind else {
                            return Err(());
                        };
                        let Some(site) = self
                            .input
                            .enum_pattern_sites
                            .and_then(|sites| sites.get(&alternative.hir_id))
                        else {
                            return Err(());
                        };
                        if site.def != enum_def {
                            return Err(());
                        }
                        // Unknown variants recover as match-nothing: the
                        // scan already diagnosed `UNKNOWN_VARIANT`, and the
                        // alternative never counts toward coverage.
                        let unknown = site.variant == usize::MAX;
                        let payload_len = site.payload.len();
                        let arg_count = args.map(|args| args.len()).unwrap_or(0);
                        let arity_wrong = site.record.is_none()
                            && if has_rest {
                                arg_count > payload_len
                            } else {
                                arg_count != payload_len
                            };
                        // `E.V()` on a unit variant is an arity error per
                        // spec; unknown variants skip arity reasoning
                        // entirely — there is no declared payload to
                        // compare against.
                        let unit_with_parens = !unknown
                            && site.record.is_none()
                            && payload_len == 0
                            && args.is_some()
                            && !has_rest;
                        if !unknown && (arity_wrong || unit_with_parens) {
                            self.errors.push(PrimitiveBodyError {
                                node: alternative.hir_id,
                                kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                    expected: payload_len,
                                    found: arg_count,
                                },
                            });
                        }
                        let mut alternative_constrains = false;
                        if let Some(args) = args {
                            let mut alternative_bindings: Vec<(
                                sai_hir::BindingId,
                                ConstructorFieldType,
                            )> = Vec::new();
                            for (index, arg) in args.iter().enumerate() {
                                match arg.pat.kind {
                                    PatKind::Wild => {}
                                    PatKind::Binding {
                                        mode: BindingMode::Value,
                                        binding,
                                        sub,
                                        ..
                                    } => {
                                        // Arity/unknown-variant errors are
                                        // already recorded — skip the
                                        // out-of-range binding instead of
                                        // discarding them.
                                        let Some(payload_type) =
                                            Self::pattern_payload_leaf(site, index, arg)
                                        else {
                                            continue;
                                        };
                                        // `x @ P` in payload position binds
                                        // the payload and tests `P` — a
                                        // literal (or or-alternatives of
                                        // literals) constrains coverage, so
                                        // the alternative no longer covers
                                        // its variant by itself; narrower
                                        // sub-shapes stay gated.
                                        if let Some(sub) = sub {
                                            match sub.kind {
                                                PatKind::Wild => {}
                                                PatKind::Lit(literal) => {
                                                    alternative_constrains = true;
                                                    let Some(primitive) =
                                                        primitive_of_leaf(&payload_type)
                                                    else {
                                                        return Err(());
                                                    };
                                                    self.check_match_literal_pattern(
                                                        literal, sub.hir_id, primitive,
                                                    )?;
                                                }
                                                PatKind::Or(subs)
                                                    if !subs.is_empty()
                                                        && subs.iter().all(|s| {
                                                            matches!(s.kind, PatKind::Lit(_))
                                                        }) =>
                                                {
                                                    alternative_constrains = true;
                                                    for s in subs {
                                                        let PatKind::Lit(literal) = s.kind else {
                                                            return Err(());
                                                        };
                                                        let Some(primitive) =
                                                            primitive_of_leaf(&payload_type)
                                                        else {
                                                            return Err(());
                                                        };
                                                        self.check_match_literal_pattern(
                                                            literal, s.hir_id, primitive,
                                                        )?;
                                                    }
                                                }
                                                _ => return Err(()),
                                            }
                                        }
                                        alternative_bindings.push((binding, payload_type));
                                    }
                                    _ => return Err(()),
                                }
                            }
                            // Every alternative must bind the same names
                            // with the same payload types — the lowering
                            // already diagnoses the syntactic mismatch
                            // cases; a type disagreement gates here.
                            let alt_map: std::collections::HashMap<
                                sai_hir::BindingId,
                                ConstructorFieldType,
                            > = alternative_bindings.iter().cloned().collect();
                            if !bindings_inconsistent {
                                match &or_binding_map {
                                    None => {
                                        for (binding, payload_type) in &alternative_bindings {
                                            installed.push((
                                                *binding,
                                                self.known_bindings.insert(
                                                    *binding,
                                                    local_type_of_leaf(&payload_type),
                                                ),
                                            ));
                                        }
                                        or_binding_map = Some(alt_map);
                                    }
                                    Some(expected_map) => {
                                        if *expected_map != alt_map {
                                            // The spec-invalid disagreement
                                            // is diagnosed — aborting the
                                            // whole match here would discard
                                            // that diagnostic (and every
                                            // other one collected so far)
                                            // behind the owner's fallback
                                            // gate. Keep the first
                                            // alternative's bindings and
                                            // continue best-effort instead.
                                            self.errors.push(PrimitiveBodyError {
                                                node: alternative.hir_id,
                                                kind: PrimitiveBodyErrorKind::OrPatternBindingTypeMismatch,
                                            });
                                            bindings_inconsistent = true;
                                        }
                                    }
                                }
                            }
                        }
                        self.record_expression_type(
                            alternative.hir_id,
                            LocalType::Nominal(enum_def),
                        );
                        if !unknown {
                            // Duplicates inside the or-arm itself are
                            // unreachable regardless of the arm's guard —
                            // the guard gates coverage, not redundancy. A
                            // constraining alternative (`x @ 1`) never
                            // covers its variant, so a same-variant
                            // sibling after it can still match and is not
                            // unreachable either.
                            // `arm_variants` tracks covering alternatives
                            // only — a constraining sibling leaves the
                            // variant open, but one after a covering
                            // sibling is still unreachable.
                            if covered.contains(&site.variant)
                                || arm_variants.contains(&site.variant)
                            {
                                self.errors.push(PrimitiveBodyError {
                                    node: alternative.hir_id,
                                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                                });
                            }
                            if !alternative_constrains {
                                arm_variants.insert(site.variant);
                            }
                            if arm.guard.is_none() && !alternative_constrains {
                                covered.insert(site.variant);
                            }
                        }
                    }
                    self.record_expression_type(arm.pat.hir_id, LocalType::Nominal(enum_def));
                    let body_result = arm
                        .guard
                        .map(|guard| self.check_if_condition(guard))
                        .unwrap_or(Ok(()))
                        .and_then(|_| {
                            self.check_enum_match_arm_body(arm.body, mode, expected, &mut joined)
                        });
                    self.restore_installed_bindings(&mut installed);
                    body_result?;
                    continue;
                }
                PatKind::Ctor { args, has_rest, .. } => {
                    let Some(site) = self
                        .input
                        .enum_pattern_sites
                        .and_then(|sites| sites.get(&arm.pat.hir_id))
                    else {
                        return Err(());
                    };
                    if site.def != enum_def {
                        // Wrong-enum patterns misdiagnose without nominal
                        // display; gate rather than misreport.
                        return Err(());
                    }
                    if site.variant == usize::MAX {
                        // `UNKNOWN_VARIANT` was diagnosed by the scan —
                        // the pattern matches nothing: it must not count
                        // toward exhaustiveness, and payload bindings
                        // recover as error so the arm body still checks
                        // without cascading.
                        if let Some(args) = args {
                            for arg in args {
                                if matches!(arg.pat.kind, PatKind::Wild | PatKind::Lit(_)) {
                                    continue;
                                }
                                let PatKind::Binding {
                                    mode: BindingMode::Value,
                                    binding,
                                    ..
                                } = arg.pat.kind
                                else {
                                    return Err(());
                                };
                                installed.push((
                                    binding,
                                    self.known_bindings.insert(binding, LocalType::Error(None)),
                                ));
                            }
                        }
                        let body_result = arm
                            .guard
                            .map(|guard| self.check_if_condition(guard))
                            .unwrap_or(Ok(()))
                            .and_then(|_| {
                                self.check_enum_match_arm_body(
                                    arm.body,
                                    mode,
                                    expected,
                                    &mut joined,
                                )
                            });
                        self.restore_installed_bindings(&mut installed);
                        body_result?;
                        continue;
                    }

                    // A constructor for an already-covered variant can
                    // never match — `UNREACHABLE_PATTERN` on the arm
                    // (spec 6.22.4), whether or not it carries a guard.
                    if covered.contains(&site.variant) {
                        self.errors.push(PrimitiveBodyError {
                            node: arm.pat.hir_id,
                            kind: PrimitiveBodyErrorKind::UnreachablePattern,
                        });
                    }
                    let payload = site.payload.clone();
                    let arg_count = args.map(|args| args.len()).unwrap_or(0);
                    // A rest marker `..` fills the missing trailing
                    // fields with `_` (spec 6.21.3): `n <= k` instead of
                    // `n = k` — `n > k` stays an arity error either way.
                    // Record-shaped patterns key fields by name, not
                    // position — arity does not apply; the scan validates
                    // missing/unknown/duplicate fields instead.
                    let arity_wrong = site.record.is_none()
                        && if has_rest {
                            arg_count > payload.len()
                        } else {
                            arg_count != payload.len()
                        };
                    // `E.V()` on a unit variant is an arity error per spec.
                    let unit_with_parens =
                        payload.is_empty() && site.record.is_none() && args.is_some() && !has_rest;
                    if arity_wrong || unit_with_parens {
                        self.errors.push(PrimitiveBodyError {
                            node: arm.pat.hir_id,
                            kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                expected: payload.len(),
                                found: arg_count,
                            },
                        });
                    }
                    let mut arm_covers = arm.guard.is_none();
                    if let Some(args) = args {
                        let mut literal_positions = 0usize;
                        let mut lit_checks: Vec<(usize, Lit<'_>)> = Vec::new();
                        for (index, arg) in args.iter().enumerate() {
                            let Some(payload_type) = Self::pattern_payload_leaf(site, index, arg)
                            else {
                                // Record-site args whose field name is
                                // unknown were diagnosed by the scan —
                                // install the binding as error so the arm
                                // body still checks without cascading.
                                if site.record.is_some() {
                                    if let PatKind::Binding {
                                        mode: BindingMode::Value,
                                        binding,
                                        sub: None,
                                        ..
                                    } = arg.pat.kind
                                    {
                                        installed.push((
                                            binding,
                                            self.known_bindings
                                                .insert(binding, LocalType::Error(None)),
                                        ));
                                    }
                                }
                                continue;
                            };
                            // A wildcard payload (`E.A(_)`) matches any
                            // payload value without binding it — nothing
                            // installs, nothing checks (spec 6.21.3).
                            if matches!(arg.pat.kind, PatKind::Wild) {
                                continue;
                            }
                            if let PatKind::Lit(literal) = arg.pat.kind {
                                // Literal payload patterns in record-shaped
                                // constructors would need name-keyed bool
                                // coverage recovery — gate rather than risk
                                // a wrong exhaustiveness verdict.
                                if site.record.is_some() {
                                    return Err(());
                                }
                                // A literal payload pattern constrains the
                                // payload value in place: the literal
                                // checks against the payload type exactly
                                // like a top-level literal pattern checks
                                // against the scrutinee type. The arm can
                                // never cover the variant by itself; bool
                                // positions recover coverage across arms
                                // through `bool_lit_marks`.
                                literal_positions += 1;
                                if literal_positions > 1 {
                                    // Cross-product coverage of several
                                    // literal positions is the decision-
                                    // tree analysis this kernel does not
                                    // perform — gate rather than risk a
                                    // wrong exhaustiveness verdict.
                                    return Err(());
                                }
                                arm_covers = false;
                                let Some(primitive) = primitive_of_leaf(&payload_type) else {
                                    return Err(());
                                };
                                self.check_match_literal_pattern(
                                    literal,
                                    arg.pat.hir_id,
                                    primitive,
                                )?;
                                lit_checks.push((index, literal));
                                continue;
                            }
                            let PatKind::Binding {
                                mode: BindingMode::Value,
                                binding,
                                sub,
                                ..
                            } = arg.pat.kind
                            else {
                                return Err(());
                            };
                            // `x @ P` in payload position binds the payload
                            // and tests `P` against it — a literal sub-pattern
                            // constrains the payload exactly like an in-place
                            // literal, so it shares the coverage accounting;
                            // or-alternatives of literals do the same per
                            // alternative. Narrower sub-shapes (ranges,
                            // nested constructors) stay gated.
                            if let Some(sub) = sub {
                                match sub.kind {
                                    PatKind::Wild => {}
                                    PatKind::Lit(literal) => {
                                        if site.record.is_some() {
                                            return Err(());
                                        }
                                        literal_positions += 1;
                                        if literal_positions > 1 {
                                            return Err(());
                                        }
                                        arm_covers = false;
                                        let Some(primitive) = primitive_of_leaf(&payload_type)
                                        else {
                                            return Err(());
                                        };
                                        self.check_match_literal_pattern(
                                            literal, sub.hir_id, primitive,
                                        )?;
                                        lit_checks.push((index, literal));
                                    }
                                    PatKind::Or(subs)
                                        if !subs.is_empty()
                                            && subs
                                                .iter()
                                                .all(|s| matches!(s.kind, PatKind::Lit(_))) =>
                                    {
                                        if site.record.is_some() {
                                            return Err(());
                                        }
                                        literal_positions += 1;
                                        if literal_positions > 1 {
                                            return Err(());
                                        }
                                        arm_covers = false;
                                        for s in subs {
                                            let PatKind::Lit(literal) = s.kind else {
                                                return Err(());
                                            };
                                            let Some(primitive) = primitive_of_leaf(&payload_type)
                                            else {
                                                return Err(());
                                            };
                                            self.check_match_literal_pattern(
                                                literal, s.hir_id, primitive,
                                            )?;
                                        }
                                    }
                                    _ => return Err(()),
                                }
                            }
                            installed.push((
                                binding,
                                self.known_bindings
                                    .insert(binding, local_type_of_leaf(&payload_type)),
                            ));
                        }
                        if arm.guard.is_none() && lit_checks.len() == 1 {
                            let (lit_index, literal) = lit_checks[0];
                            let others_cover = args.iter().enumerate().all(|(index, arg)| {
                                index == lit_index
                                    || matches!(
                                        arg.pat.kind,
                                        PatKind::Wild
                                            | PatKind::Binding {
                                                mode: BindingMode::Value,
                                                sub: None,
                                                ..
                                            }
                                    )
                                    || matches!(
                                        arg.pat.kind,
                                        PatKind::Binding {
                                            mode: BindingMode::Value,
                                            sub: Some(sub),
                                            ..
                                        } if matches!(sub.kind, PatKind::Wild)
                                    )
                            });
                            if others_cover
                                && payload.get(lit_index).is_some_and(|ty| {
                                    *ty == ConstructorFieldType::Primitive(PrimTy::Bool)
                                })
                            {
                                let marks =
                                    bool_lit_marks.entry((site.variant, lit_index)).or_default();
                                match literal {
                                    Lit::Bool(true) => marks[1] = true,
                                    Lit::Bool(false) => marks[0] = true,
                                    _ => {}
                                }
                            }
                        }
                    }
                    if arm_covers {
                        covered.insert(site.variant);
                    }
                }
                _ => return Err(()),
            }
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| {
                    self.check_enum_match_arm_body(arm.body, mode, expected, &mut joined)
                });
            self.restore_installed_bindings(&mut installed);
            body_result?;
        }
        if !catch_all {
            // Coverage is per-position: both boolean literals must
            // appear in the SAME payload position across the unguarded
            // arms — `true` in one position and `false` in another leave
            // the cross-product unmatched.
            for ((variant, _position), marks) in &bool_lit_marks {
                if marks[0] && marks[1] {
                    covered.insert(*variant);
                }
            }
            let variant_count = self
                .input
                .enum_variant_counts
                .and_then(|counts| counts.get(&enum_def))
                .copied()
                .unwrap_or(usize::MAX);
            if covered.len() != variant_count {
                self.errors.push(PrimitiveBodyError {
                    node: scrutinee.hir_id,
                    kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
                });
            }
        }
        Ok(joined)
    }

    fn check_enum_match_arm_body(
        &mut self,
        body: &'hir Expr<'hir>,
        mode: EnumMatchMode,
        expected: LocalType,
        joined: &mut Option<LocalType>,
    ) -> Result<(), ()> {
        match mode {
            EnumMatchMode::Unit => self.check_unit_match_arm_body(body),
            EnumMatchMode::Expected(_) => self.check_match_arm_body_expected(body, expected),
            EnumMatchMode::LiteralJoin => self.join_literal_arm_site(body, joined),
        }
    }

    fn install_enum_arm_bindings(
        &mut self,
        arm: &'hir Arm<'hir>,
        enum_def: sai_hir::DefId,
        installed: &mut Vec<(BindingId, Option<LocalType>)>,
    ) -> Result<(), ()> {
        if let PatKind::Binding {
            mode: BindingMode::Value,
            binding,
            sub: None,
            ..
        } = arm.pat.kind
        {
            installed.push((
                binding,
                self.known_bindings
                    .insert(binding, LocalType::Nominal(enum_def)),
            ));
        }
        Ok(())
    }

    /// Validates one unreachable enum arm's constructor pattern without
    /// coverage tracking: literal payloads check against their payload
    /// types exactly like reachable arms, bindings install for the arm
    /// body, wildcards skip. Coverage and reachability are irrelevant —
    /// the arm can never execute — but the pattern's own type errors are
    /// still spec-mandated diagnostics.
    fn validate_unreachable_enum_ctor_pattern(
        &mut self,
        pattern: &sai_hir::patterns::Pat<'hir>,
        enum_def: sai_hir::DefId,
        installed: &mut Vec<(BindingId, Option<LocalType>)>,
    ) -> Result<Vec<(BindingId, ConstructorFieldType)>, ()> {
        let PatKind::Ctor { args, has_rest, .. } = pattern.kind else {
            return Err(());
        };
        let Some(site) = self
            .input
            .enum_pattern_sites
            .and_then(|sites| sites.get(&pattern.hir_id))
        else {
            return Err(());
        };
        if site.def != enum_def || site.variant == usize::MAX {
            // Unknown or foreign variants were already diagnosed by the
            // scan — nothing more to validate against.
            return Ok(Vec::new());
        }
        let payload = site.payload.clone();
        let arg_count = args.map(|args| args.len()).unwrap_or(0);
        // Arity mismatches are spec-mandated diagnostics regardless of
        // reachability — mirror the reachable path exactly.
        // Record-shaped patterns key fields by name — arity does not
        // apply; the scan validates the fields instead.
        let arity_wrong = site.record.is_none()
            && if has_rest {
                arg_count > payload.len()
            } else {
                arg_count != payload.len()
            };
        let unit_with_parens =
            payload.is_empty() && site.record.is_none() && args.is_some() && !has_rest;
        if arity_wrong || unit_with_parens {
            self.errors.push(PrimitiveBodyError {
                node: pattern.hir_id,
                kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                    expected: payload.len(),
                    found: arg_count,
                },
            });
        }
        let mut bindings = Vec::new();
        let mut unsupported = false;
        if let Some(args) = args {
            for (index, arg) in args.iter().enumerate() {
                let Some(payload_type) = Self::pattern_payload_leaf(site, index, arg) else {
                    continue;
                };
                match arg.pat.kind {
                    PatKind::Wild => {}
                    PatKind::Lit(literal) => {
                        // Best-effort: one unsupported or erroring literal
                        // must not stop the remaining payload positions
                        // from validating. Literal positions are primitive
                        // only — a literal at a nominal position gates
                        // with the nominal-display slice.
                        if let Some(primitive) = primitive_of_leaf(&payload_type) {
                            let _ = self.check_match_literal_pattern(
                                literal,
                                arg.pat.hir_id,
                                primitive,
                            );
                        }
                    }
                    PatKind::Binding {
                        mode: BindingMode::Value,
                        binding,
                        sub,
                        ..
                    } => {
                        // The binding's type is the payload type regardless
                        // of the sub-pattern — `x @ 0` binds exactly like a
                        // plain `x` for consistency across or-alternatives.
                        // Literal sub-patterns validate like payload
                        // literals; deeper sub-patterns skip soft.
                        if let Some(sub) = sub {
                            if let PatKind::Lit(literal) = sub.kind {
                                if let Some(primitive) = primitive_of_leaf(&payload_type) {
                                    let _ = self.check_match_literal_pattern(
                                        literal, sub.hir_id, primitive,
                                    );
                                }
                            } else {
                                unsupported = true;
                            }
                        }
                        installed.push((
                            binding,
                            self.known_bindings
                                .insert(binding, local_type_of_leaf(&payload_type)),
                        ));
                        bindings.push((binding, payload_type));
                    }
                    // Nested or otherwise unsupported payload shapes skip —
                    // the arm never executes, so soft-gating must not stop
                    // the sibling positions from validating.
                    _ => unsupported = true,
                }
            }
        }
        let _ = unsupported;
        Ok(bindings)
    }

    fn restore_installed_bindings(&mut self, installed: &mut Vec<(BindingId, Option<LocalType>)>) {
        for (binding, previous) in installed.drain(..) {
            match previous {
                Some(previous) => {
                    self.known_bindings.insert(binding, previous);
                }
                None => {
                    self.known_bindings.remove(&binding);
                }
            }
        }
    }

    /// `Str`-scrutinee match in tail position: arms join against the
    /// expected tail type exactly like primitive scrutinee matches.
    fn check_str_match_tail(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        expected: LocalType,
    ) -> Result<LocalType, ()> {
        let mut catch_all = false;
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        for arm in arms {
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                let mut scratch_catch_all = false;
                self.check_str_arm_pattern(arm, &mut scratch_catch_all, &mut arm_binding)?;
            } else {
                self.check_str_arm_pattern(arm, &mut catch_all, &mut arm_binding)?;
            }
            let guard_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()));
            let body_result = self.check_match_arm_body_expected(arm.body, expected);
            self.restore_arm_binding(&mut arm_binding);
            guard_result?;
            body_result?;
        }
        if !catch_all {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(expected)
    }

    fn check_match_tail(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        source: MatchSource,
        expected: LocalType,
    ) -> Result<LocalType, ()> {
        // `if let`/`while let` desugar to spec-equivalent matches
        // (spec 6.14.2): the arm and scrutinee checking is
        // source-agnostic, so all three sources admit alike.
        if !matches!(
            source,
            MatchSource::Normal | MatchSource::IfLet | MatchSource::WhileLet
        ) {
            return Err(());
        }
        if let Some(enum_def) = self.enum_scrutinee_def(scrutinee) {
            return self.check_enum_match_tail(scrutinee, arms, enum_def, expected);
        }
        if matches!(scrutinee.kind, ExprKind::Call { .. }) {
            if let Ok(LocalType::Str) = self.check_direct_call(scrutinee) {
                return self.check_str_match_tail(scrutinee, arms, expected);
            }
        } else if matches!(scrutinee.kind, ExprKind::Path(_))
            && self
                .resolve_local_path(scrutinee)
                .is_ok_and(|local_type| matches!(local_type, LocalType::Str))
        {
            return self.check_str_match_tail(scrutinee, arms, expected);
        }
        // `match (a, b)` — an inline tuple construction — synthesizes
        // the composite scrutinee type element-wise exactly like an
        // unannotated `let` initializer does, so the destructuring
        // arms check against the same shapes a bound copy drives.
        if matches!(scrutinee.kind, ExprKind::Tuple(_)) {
            if let Ok(check) = self.check_initializer_value(scrutinee, None) {
                if let LocalType::Composite(composite) = check.local_type {
                    return self
                        .check_tuple_match_arms(
                            scrutinee,
                            arms,
                            composite,
                            EnumMatchMode::Expected(expected),
                        )
                        .map(|_| expected);
                }
            }
        }
        // A tuple scrutinee — `match t { (a, b) => .. }` — destructures
        // leaf-wise through the same walk tuple `let` destructuring
        // uses (spec 6.21.2, 6.22).
        if matches!(scrutinee.kind, ExprKind::Path(_))
            && let Ok(LocalType::Composite(composite)) = self.check_local_path(scrutinee)
        {
            return self
                .check_tuple_match_arms(
                    scrutinee,
                    arms,
                    composite,
                    EnumMatchMode::Expected(expected),
                )
                .map(|_| expected);
        }
        let scrutinee_type = if matches!(scrutinee.kind, ExprKind::Call { .. }) {
            // A signed direct call scrutinee types through the call
            // walk: nominal outputs take the enum arm checking,
            // primitive outputs drive the pattern checking below.
            match self.check_direct_call(scrutinee) {
                Ok(LocalType::Nominal(enum_def)) => {
                    return self.check_enum_match_tail(scrutinee, arms, enum_def, expected);
                }
                Ok(LocalType::Concrete(primitive)) => primitive,
                _ => return Err(()),
            }
        } else {
            self.check_primitive_match_scrutinee(scrutinee, arms)?
        };
        let mut catch_all = false;
        // Bool literal coverage: `match flag { true => …, false => … }` is
        // exhaustive without a catch-all (§6.22).
        let mut bool_cover = (false, false);
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        for arm in arms {
            if catch_all && !arm.synthesized {
                // An arm after an unguarded catch-all can never match
                // (§6.22.4): diagnose but still check its body — the arm's
                // own pattern binding stays visible to that body. A
                // synthesized `if let`/`while let` fallback arm is never
                // diagnosed — it is not user code.
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                // The pattern still type-checks even though it can never
                // match — spec 6.22.4 checks every arm. Scratch coverage
                // state keeps the validation from touching the real
                // exhaustiveness tracking.
                let mut scratch_catch_all = false;
                let mut scratch_bool_cover = (false, false);
                let _ = self.check_match_arm_pattern(
                    arm,
                    scrutinee_type,
                    &mut scratch_catch_all,
                    &mut scratch_bool_cover,
                    &mut arm_binding,
                );
                let guard_result = arm
                    .guard
                    .map(|guard| self.check_if_condition(guard))
                    .unwrap_or(Ok(()));
                let body_result = self.check_match_arm_body_expected(arm.body, expected);
                self.restore_arm_binding(&mut arm_binding);
                guard_result?;
                body_result?;
                continue;
            }
            self.check_match_arm_pattern(
                arm,
                scrutinee_type,
                &mut catch_all,
                &mut bool_cover,
                &mut arm_binding,
            )?;
            // Arm patterns bind only inside their arm body — restore the
            // previous binding (or its absence) so sibling arms and the
            // enclosing scope never observe the arm-local name. A guard
            // runs inside the same scope with the binding installed.
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| self.check_match_arm_body_expected(arm.body, expected));
            self.restore_arm_binding(&mut arm_binding);
            body_result?;
        }
        if !catch_all
            && !(scrutinee_type == PrimTy::Bool && bool_cover == (true, true))
            && !integer_patterns_cover_domain(arms, scrutinee_type)
        {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(expected)
    }

    // An arm body's expected type: concrete locals check through the
    // shared expected path; `Str` arms check through the Str branch-tail
    // walk so `let s: Str = match c { .. }` joins the slice.
    /// Whether any error at or past `floor` is a hard error — warnings
    /// like `UNREACHABLE_PATTERN` never make a body fail on their own.
    fn has_hard_errors_since(&self, floor: usize) -> bool {
        self.errors[floor..]
            .iter()
            .any(|error| !matches!(error.kind, PrimitiveBodyErrorKind::UnreachablePattern))
    }

    /// Check the arms of a match over a tuple-typed binding. Every
    /// admitted pattern is irrefutable — tuple patterns destructure
    /// through `bind_tuple_pattern` like tuple `let` destructuring, and
    /// wildcard or plain binding arms catch all — so the first
    /// unguarded arm exhausts the match and later arms diagnose
    /// unreachable (spec 6.21.2, 6.22). Guards make their arm
    /// refutable; a match whose arms are all guarded is non-exhaustive.
    /// Whether every leaf of a destructuring arm pattern is
    /// irrefutable — wildcards, plain bindings, and recursively
    /// irrefutable nested patterns. A single literal leaf makes the
    /// whole pattern refutable, so the arm can never serve as the
    /// catch-all.
    fn tuple_arm_pattern_irrefutable(pattern: &Pat<'hir>) -> bool {
        match pattern.kind {
            PatKind::Wild
            | PatKind::Binding {
                mode: BindingMode::Value | BindingMode::Var,
                sub: None,
                ..
            } => true,
            PatKind::Tuple(nested) => nested.iter().all(Self::tuple_arm_pattern_irrefutable),
            // A slice pattern on a fixed-length array is irrefutable
            // when its leaves are: the rest marker only absorbs the
            // middle of a length the array type already fixes.
            PatKind::Slice { before, after, .. } => before
                .iter()
                .chain(after.iter())
                .all(Self::tuple_arm_pattern_irrefutable),
            _ => false,
        }
    }

    fn check_tuple_match_arms(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        composite: usize,
        mode: EnumMatchMode,
    ) -> Result<(), ()> {
        let expected = match mode {
            EnumMatchMode::Expected(expected) => expected,
            _ => LocalType::Error(None),
        };
        let mut joined: Option<LocalType> = None;
        let mut exhaustive = false;
        for arm in arms {
            if exhaustive && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
            }
            let composite_type = self.composite_types.get(composite).cloned();
            match arm.pat.kind {
                // Slice patterns against array scrutinees destructure
                // like the `let` slice checker (spec 6.21.2): the arity
                // tests the array's fixed length — exact without a
                // rest marker, fitting inside with one — and the
                // prefix/suffix elements bind the element type. Fixed
                // lengths make an unguarded slice arm irrefutable, so
                // it catches all like the tuple arm does.
                PatKind::Slice {
                    before,
                    rest,
                    after,
                } => {
                    if matches!(rest, Some(Some(_))) {
                        return Err(());
                    }
                    match self.composite_types.get(composite).cloned() {
                        Some(CompositeType::Array { elem, len }) => {
                            let exact = before.len() + after.len();
                            let mismatched = if rest.is_some() {
                                exact > len
                            } else {
                                exact != len
                            };
                            if mismatched {
                                self.errors.push(PrimitiveBodyError {
                                    node: arm.pat.hir_id,
                                    kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                        expected: len,
                                        found: exact,
                                    },
                                });
                            }
                            for pattern in before.iter().chain(after.iter()) {
                                self.bind_tuple_pattern(std::slice::from_ref(pattern), &[elem])?;
                            }
                        }
                        // A slice pattern over a non-array composite —
                        // `match t { [a, b] => .. }` at a tuple — is a
                        // type mismatch, not a gate (spec 6.21.3): the
                        // pattern elements bind as errors so the arm
                        // body still checks without cascading.
                        Some(_) => {
                            let Some(found) =
                                self.pattern_mismatch_operand(LocalType::Composite(composite))
                            else {
                                return Err(());
                            };
                            self.errors.push(PrimitiveBodyError {
                                node: arm.pat.hir_id,
                                kind: PrimitiveBodyErrorKind::PatternTypeMismatch {
                                    pattern_tuple: false,
                                    found,
                                },
                            });
                            self.bind_error_pattern_elements(before);
                            self.bind_error_pattern_elements(after);
                        }
                        None => return Err(()),
                    }
                }
                PatKind::Tuple(patterns) => {
                    match composite_type.clone() {
                        Some(CompositeType::Tuple(element_types)) => {
                            if patterns.len() != element_types.len() {
                                self.errors.push(PrimitiveBodyError {
                                    node: arm.pat.hir_id,
                                    kind: PrimitiveBodyErrorKind::PatternArityMismatch {
                                        expected: element_types.len(),
                                        found: patterns.len(),
                                    },
                                });
                            }
                            self.bind_tuple_pattern(patterns, &element_types)?;
                            if patterns.len() > element_types.len() {
                                self.bind_error_pattern_elements(&patterns[element_types.len()..]);
                            }
                        }
                        // A tuple pattern over a non-tuple composite —
                        // `match arr { (a, b) => .. }` at an array —
                        // diagnoses like the slice cross-kind arm.
                        Some(_) => {
                            let Some(found) =
                                self.pattern_mismatch_operand(LocalType::Composite(composite))
                            else {
                                return Err(());
                            };
                            self.errors.push(PrimitiveBodyError {
                                node: arm.pat.hir_id,
                                kind: PrimitiveBodyErrorKind::PatternTypeMismatch {
                                    pattern_tuple: true,
                                    found,
                                },
                            });
                            self.bind_error_pattern_elements(patterns);
                        }
                        None => return Err(()),
                    }
                }
                PatKind::Wild => {}
                PatKind::Binding {
                    mode: bind_mode @ (BindingMode::Value | BindingMode::Var),
                    binding,
                    sub: None,
                    ..
                } => {
                    self.binding_nodes.insert(binding, arm.pat.hir_id);
                    if bind_mode == BindingMode::Var {
                        self.mutable_bindings.insert(binding);
                    }
                    self.known_bindings
                        .insert(binding, LocalType::Composite(composite));
                }
                _ => return Err(()),
            }
            let guard_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()));
            let body_result = match mode {
                EnumMatchMode::Unit => self.check_unit_match_arm_body(arm.body),
                EnumMatchMode::Expected(_) => {
                    self.check_match_arm_body_expected(arm.body, expected)
                }
                EnumMatchMode::LiteralJoin => self.join_literal_arm_site(arm.body, &mut joined),
            };
            guard_result?;
            body_result?;
            // Only an irrefutable unguarded arm exhausts the match:
            // literal leaves anywhere in a destructuring pattern make
            // it refutable, so the arm matches conditionally exactly
            // like a scalar literal arm does.
            if arm.guard.is_none() && Self::tuple_arm_pattern_irrefutable(&arm.pat) {
                exhaustive = true;
            }
        }
        if !exhaustive {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        Ok(())
    }

    fn check_match_arm_body_expected(
        &mut self,
        body: &'hir Expr<'hir>,
        expected: LocalType,
    ) -> Result<(), ()> {
        match expected {
            LocalType::Concrete(expected) => self.check_expr_expected(body, expected),
            LocalType::Str => self.check_str_branch_tail(body),
            LocalType::Composite(_) => self.check_composite_expr_expected(body, expected),
            LocalType::Nominal(def) => self.check_nominal_tail_expr(body, def),
            _ => Err(()),
        }
    }

    /// Primitive const patterns carry their declared type through the
    /// driver's const-site table. Their values are opaque to this bounded
    /// exhaustiveness implementation, so they neither cover a Bool domain
    /// nor count as a catch-all.
    fn check_match_const_pattern(
        &mut self,
        pattern_node: HirId,
        diagnostic_node: HirId,
        scrutinee_type: PrimTy,
    ) -> Result<(), ()> {
        let Some(const_type) = self
            .input
            .const_path_types
            .and_then(|types| types.get(&pattern_node))
        else {
            return Err(());
        };
        let found = match const_type {
            ConstPathType::Primitive(primitive) => ScalarType::Primitive(*primitive),
            ConstPathType::Str => ScalarType::Str,
        };
        if matches!(found, ScalarType::Primitive(PrimTy::F32 | PrimTy::F64)) {
            self.errors.push(PrimitiveBodyError {
                node: diagnostic_node,
                kind: PrimitiveBodyErrorKind::ConstPatternType { found },
            });
            return Ok(());
        }
        let expected = ScalarType::Primitive(scrutinee_type);
        if found != expected {
            self.errors.push(PrimitiveBodyError {
                node: diagnostic_node,
                kind: PrimitiveBodyErrorKind::ScalarTypeMismatch { expected, found },
            });
        }
        Ok(())
    }

    /// Validates one arm's pattern under the bounded exhaustiveness rule:
    /// literal patterns check against the scrutinee type, wildcard and plain
    /// `binding` patterns mark the catch-all (with the binding installed at
    /// `scrutinee_type`), guards on non-binding arms gate, and Bool literal
    /// patterns record domain coverage in `bool_cover`.
    fn check_match_arm_pattern(
        &mut self,
        arm: &'hir Arm<'hir>,
        scrutinee_type: PrimTy,
        catch_all: &mut bool,
        bool_cover: &mut (bool, bool),
        arm_binding: &mut Option<(BindingId, Option<LocalType>)>,
    ) -> Result<(), ()> {
        match arm.pat.kind {
            PatKind::Lit(literal) => {
                // A guarded arm cannot fail its pattern but its guard may,
                // so it does not count toward Bool-domain coverage.
                if arm.guard.is_none() {
                    if let Lit::Bool(value) = literal {
                        if value {
                            bool_cover.0 = true;
                        } else {
                            bool_cover.1 = true;
                        }
                    }
                }
                self.check_match_literal_pattern(literal, arm.pat.hir_id, scrutinee_type)?
            }
            // `l1 | l2 | …` alternatives must all be literals — a binding or
            // wildcard inside an or-pattern is outside this slice. Diagnosing
            // at the arm pattern's node keeps the taint walk keyed on
            // `arm.pat.hir_id` correct.
            PatKind::Or(alternatives) => {
                if alternatives.is_empty() {
                    return Err(());
                }
                for alternative in alternatives {
                    match alternative.kind {
                        PatKind::Lit(literal) => {
                            if arm.guard.is_none() {
                                if let Lit::Bool(value) = literal {
                                    if value {
                                        bool_cover.0 = true;
                                    } else {
                                        bool_cover.1 = true;
                                    }
                                }
                            }
                            self.check_match_literal_pattern(
                                literal,
                                arm.pat.hir_id,
                                scrutinee_type,
                            )?;
                        }
                        PatKind::Ctor {
                            args: None,
                            has_rest: false,
                            ..
                        } => {
                            self.check_match_const_pattern(
                                alternative.hir_id,
                                arm.pat.hir_id,
                                scrutinee_type,
                            )?;
                        }
                        _ => return Err(()),
                    }
                }
            }
            // Range bounds must both be literals or scalar const paths —
            // open bounds stay gated. Diagnosing at the arm
            // pattern's node keeps the taint walk keyed on
            // `arm.pat.hir_id` correct.
            PatKind::Range {
                start,
                end,
                inclusive,
            } => {
                if !(crate::typeck::literal::is_integer_primitive(scrutinee_type)
                    || matches!(scrutinee_type, PrimTy::Char | PrimTy::Byte))
                {
                    self.errors.push(PrimitiveBodyError {
                        node: arm.pat.hir_id,
                        kind: PrimitiveBodyErrorKind::RangePatternType {
                            found: scrutinee_type,
                        },
                    });
                    return Ok(());
                }
                if start.is_none() && end.is_none() {
                    return Err(());
                }
                for bound in [start, end].into_iter().flatten() {
                    match bound {
                        PatRangeEnd::Lit(literal) => {
                            self.check_match_literal_pattern(
                                literal,
                                arm.pat.hir_id,
                                scrutinee_type,
                            )?;
                        }
                        PatRangeEnd::Path(path) => {
                            self.check_match_const_pattern(
                                path.hir_id,
                                arm.pat.hir_id,
                                scrutinee_type,
                            )?;
                        }
                    }
                }
                // §6.21.3: `a ≤ b` for `..=`, `a < b` for `..` — an empty
                // range is `EMPTY_RANGE_PATTERN`.
                if literal_range_is_empty(&start, &end, inclusive) == Some(true) {
                    self.errors.push(PrimitiveBodyError {
                        node: arm.pat.hir_id,
                        kind: PrimitiveBodyErrorKind::EmptyRangePattern,
                    });
                }
            }
            PatKind::Ctor {
                args: None,
                has_rest: false,
                ..
            } => {
                self.check_match_const_pattern(arm.pat.hir_id, arm.pat.hir_id, scrutinee_type)?;
            }
            PatKind::Wild => *catch_all = arm.guard.is_none(),
            // `x @ P` binds the scrutinee and tests `P` — coverage and
            // literal checks come from the sub-pattern (spec N-C-24).
            PatKind::Binding {
                mode: BindingMode::Value,
                binding,
                sub: Some(sub),
                ..
            } => {
                *arm_binding = Some((
                    binding,
                    self.known_bindings
                        .insert(binding, LocalType::Concrete(scrutinee_type)),
                ));
                match sub.kind {
                    PatKind::Wild => *catch_all = arm.guard.is_none(),
                    PatKind::Lit(literal) => {
                        if arm.guard.is_none() {
                            if let Lit::Bool(value) = literal {
                                if value {
                                    bool_cover.0 = true;
                                } else {
                                    bool_cover.1 = true;
                                }
                            }
                        }
                        self.check_match_literal_pattern(literal, sub.hir_id, scrutinee_type)?
                    }
                    PatKind::Or(alternatives)
                        if !alternatives.is_empty()
                            && alternatives.iter().all(|alternative| {
                                matches!(alternative.kind, PatKind::Lit(_))
                                    || matches!(
                                        alternative.kind,
                                        PatKind::Ctor {
                                            args: None,
                                            has_rest: false,
                                            ..
                                        }
                                    )
                            }) =>
                    {
                        for alternative in alternatives {
                            match alternative.kind {
                                PatKind::Lit(literal) => {
                                    if arm.guard.is_none() {
                                        if let Lit::Bool(value) = literal {
                                            if value {
                                                bool_cover.0 = true;
                                            } else {
                                                bool_cover.1 = true;
                                            }
                                        }
                                    }
                                    self.check_match_literal_pattern(
                                        literal,
                                        alternative.hir_id,
                                        scrutinee_type,
                                    )?;
                                }
                                PatKind::Ctor {
                                    args: None,
                                    has_rest: false,
                                    path,
                                    ..
                                } => {
                                    self.check_match_const_pattern(
                                        path.hir_id,
                                        sub.hir_id,
                                        scrutinee_type,
                                    )?;
                                }
                                _ => return Err(()),
                            }
                        }
                    }
                    PatKind::Range {
                        start,
                        end,
                        inclusive,
                    } => {
                        if !(crate::typeck::literal::is_integer_primitive(scrutinee_type)
                            || matches!(scrutinee_type, PrimTy::Char | PrimTy::Byte))
                        {
                            self.errors.push(PrimitiveBodyError {
                                node: sub.hir_id,
                                kind: PrimitiveBodyErrorKind::RangePatternType {
                                    found: scrutinee_type,
                                },
                            });
                            return Ok(());
                        }
                        if start.is_none() && end.is_none() {
                            return Err(());
                        }
                        for bound in [start, end].into_iter().flatten() {
                            match bound {
                                PatRangeEnd::Lit(literal) => {
                                    self.check_match_literal_pattern(
                                        literal,
                                        sub.hir_id,
                                        scrutinee_type,
                                    )?;
                                }
                                PatRangeEnd::Path(path) => {
                                    self.check_match_const_pattern(
                                        path.hir_id,
                                        sub.hir_id,
                                        scrutinee_type,
                                    )?;
                                }
                            }
                        }
                        if literal_range_is_empty(&start, &end, inclusive) == Some(true) {
                            self.errors.push(PrimitiveBodyError {
                                node: sub.hir_id,
                                kind: PrimitiveBodyErrorKind::EmptyRangePattern,
                            });
                        }
                    }
                    PatKind::Ctor {
                        args: None,
                        has_rest: false,
                        path,
                        ..
                    } => {
                        self.check_match_const_pattern(path.hir_id, sub.hir_id, scrutinee_type)?;
                    }
                    _ => return Err(()),
                }
            }
            PatKind::Binding {
                mode: BindingMode::Value,
                binding,
                sub: None,
                ..
            } => {
                // A guarded binding arm is not a catch-all — the guard may
                // fail, so an unguarded catch-all arm is still required.
                *catch_all = arm.guard.is_none();
                *arm_binding = Some((
                    binding,
                    self.known_bindings
                        .insert(binding, LocalType::Concrete(scrutinee_type)),
                ));
            }
            // A tuple pattern can never match a primitive scrutinee — a
            // type mismatch per spec 6.21.2, diagnosed instead of aborting
            // so genuine errors in other arms survive.
            PatKind::Tuple(_) => {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::TuplePatternOnNonTuple,
                });
            }
            _ => return Err(()),
        }
        self.record_expression_type(arm.pat.hir_id, LocalType::Concrete(scrutinee_type));
        Ok(())
    }

    fn check_match_literal_pattern(
        &mut self,
        literal: Lit<'hir>,
        node: HirId,
        scrutinee_type: PrimTy,
    ) -> Result<(), ()> {
        let Some(kind) = primitive_literal_kind(literal) else {
            // `Str` and byte-string literals never match a primitive
            // scrutinee — they mismatch unconditionally rather than
            // gating the whole body.
            self.errors.push(PrimitiveBodyError {
                node,
                kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                    expected: ScalarType::Primitive(scrutinee_type),
                    found: scalar_literal_kind(literal),
                },
            });
            return Ok(());
        };
        match check_primitive_literal(
            scrutinee_type,
            literal,
            self.input.symbols,
            self.input.pointer_width,
        ) {
            PrimitiveLiteralResult::Match => {}
            PrimitiveLiteralResult::OutOfRange => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::LiteralOutOfRange {
                        expected: scrutinee_type,
                        found: kind,
                    },
                });
            }
            PrimitiveLiteralResult::TypeMismatch => {
                self.errors.push(PrimitiveBodyError {
                    node,
                    kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                        expected: scrutinee_type,
                        found: kind,
                    },
                });
            }
        }
        Ok(())
    }

    fn restore_arm_binding(&mut self, arm_binding: &mut Option<(BindingId, Option<LocalType>)>) {
        if let Some((binding, previous)) = arm_binding.take() {
            match previous {
                Some(previous) => {
                    self.known_bindings.insert(binding, previous);
                }
                None => {
                    self.known_bindings.remove(&binding);
                }
            }
        }
    }

    /// Unannotated `let x = if flag { 1 } else { 2 }` joins both branch
    /// literal tails as sites of one shared literal variable — the
    /// `var x = 1; x = 2` join — so the local resolves later through the
    /// usual tail/annotation path. Only empty branches with a literal tail
    /// are admitted: statement-bearing branches, `else if` chains, and a
    /// missing `else` stay gated.
    fn check_literal_join_if(
        &mut self,
        condition: &'hir Expr<'hir>,
        then: &'hir Block<'hir>,
        els: Option<&'hir Expr<'hir>>,
    ) -> Result<LocalType, ()> {
        // `else` blocks and `else if` chains join through the same
        // shared variable — nested branch `if`s contribute their own
        // sites through the arm-site recursion.
        let mut joined = None;
        self.join_literal_if_chain(condition, then, els, &mut joined)?;
        // Both branches diverging leaves `β` unfixed — the `if` yields
        // `!`.
        Ok(joined.unwrap_or(LocalType::Error(None)))
    }

    /// Unannotated `let x = match value { 0 => 1, _ => 2 }` joins the arm
    /// body literals as sites of one shared literal variable, like the `if`
    /// join. Pattern and scrutinee admission mirrors `check_match_tail`;
    /// every arm body must be a literal tail (a third literal site or a
    /// kind mismatch gates through the shared additional-site machinery).
    fn check_literal_join_match(
        &mut self,
        scrutinee: &'hir Expr<'hir>,
        arms: &'hir [Arm<'hir>],
        source: MatchSource,
    ) -> Result<LocalType, ()> {
        // `if let`/`while let` desugar to spec-equivalent matches
        // (spec 6.14.2): the arm and scrutinee checking is
        // source-agnostic, so all three sources admit alike.
        if !matches!(
            source,
            MatchSource::Normal | MatchSource::IfLet | MatchSource::WhileLet
        ) {
            return Err(());
        }
        // An enum scrutinee joins the arm bodies through the same
        // literal-site machinery — the join never depends on the
        // scrutinee's type, only the pattern checking does.
        if let Some(enum_def) = self.enum_scrutinee_def(scrutinee) {
            return self
                .check_enum_match_arms(scrutinee, arms, enum_def, EnumMatchMode::LiteralJoin)
                .map(|joined| joined.unwrap_or(LocalType::Error(None)));
        }
        if matches!(scrutinee.kind, ExprKind::Path(_))
            && self
                .resolve_local_path(scrutinee)
                .is_ok_and(|local_type| matches!(local_type, LocalType::Str))
        {
            return self.check_str_literal_join_match(scrutinee, arms);
        }
        let scrutinee_type = if matches!(scrutinee.kind, ExprKind::Call { .. }) {
            // A signed direct call scrutinee types through the call walk —
            // once: nominal outputs take the enum arm checking, `Str`
            // outputs the str join, primitive outputs drive the pattern
            // checking below. Re-checking the call per outcome would
            // re-walk its arguments and multiply nested-initializer scans.
            match self.check_direct_call(scrutinee) {
                Ok(LocalType::Nominal(enum_def)) => {
                    return self
                        .check_enum_match_arms(
                            scrutinee,
                            arms,
                            enum_def,
                            EnumMatchMode::LiteralJoin,
                        )
                        .map(|joined| joined.unwrap_or(LocalType::Error(None)));
                }
                Ok(LocalType::Str) => {
                    return self.check_str_literal_join_match(scrutinee, arms);
                }
                Ok(LocalType::Concrete(primitive)) => primitive,
                _ => return Err(()),
            }
        } else {
            self.check_primitive_match_scrutinee(scrutinee, arms)?
        };
        let mut catch_all = false;
        let mut bool_cover = (false, false);
        let mut arm_binding: Option<(BindingId, Option<LocalType>)> = None;
        let mut joined = None;
        for arm in arms {
            // A synthesized `_` arm — the `if let`/`while let` desugar's
            // fallback — is never diagnosed: an irrefutable user pattern
            // would otherwise report on code the user did not write
            // (spec 6.14.2 warns on the condition pattern instead, a
            // separate slice).
            if catch_all && !arm.synthesized {
                self.errors.push(PrimitiveBodyError {
                    node: arm.pat.hir_id,
                    kind: PrimitiveBodyErrorKind::UnreachablePattern,
                });
                // Unreachable arm patterns still type-check, but on scratch
                // coverage state: a guarded binding past the catch-all must
                // not undo the decided exhaustiveness, and an unsupported
                // pattern shape in an arm that can never execute must not
                // hard-fail the function — the warning stands on its own.
                let mut scratch_catch_all = catch_all;
                let mut scratch_bool_cover = bool_cover;
                let pattern_check = self.check_match_arm_pattern(
                    arm,
                    scrutinee_type,
                    &mut scratch_catch_all,
                    &mut scratch_bool_cover,
                    &mut arm_binding,
                );
                // Valid-but-unsupported shapes (a wildcard or binding inside
                // an or-pattern, …) must not hard-fail a function over an
                // arm that never executes — the warning stands alone.
                // Shapes that can never match a primitive scrutinee
                // (payload-carrying constructor patterns) stay gated the
                // same as in reachable position: silently passing them
                // would accept spec-invalid code.
                if pattern_check.is_err()
                    && !matches!(
                        arm.pat.kind,
                        PatKind::Ctor { args: Some(_), .. } | PatKind::ImplicitMember { .. }
                    )
                {
                    // swallow: valid-per-spec but outside the slice
                } else {
                    pattern_check?;
                }
                let body_result = arm
                    .guard
                    .map(|guard| self.check_if_condition(guard))
                    .unwrap_or(Ok(()))
                    .and_then(|_| self.join_literal_arm_site(arm.body, &mut joined));
                self.restore_arm_binding(&mut arm_binding);
                body_result?;
                continue;
            }
            self.check_match_arm_pattern(
                arm,
                scrutinee_type,
                &mut catch_all,
                &mut bool_cover,
                &mut arm_binding,
            )?;
            let body_result = arm
                .guard
                .map(|guard| self.check_if_condition(guard))
                .unwrap_or(Ok(()))
                .and_then(|_| self.join_literal_arm_site(arm.body, &mut joined));
            self.restore_arm_binding(&mut arm_binding);
            body_result?;
        }
        if !catch_all
            && !(scrutinee_type == PrimTy::Bool && bool_cover == (true, true))
            && !integer_patterns_cover_domain(arms, scrutinee_type)
        {
            self.errors.push(PrimitiveBodyError {
                node: scrutinee.hir_id,
                kind: PrimitiveBodyErrorKind::NonExhaustiveMatch,
            });
        }
        // Every arm diverging leaves `β` unfixed — the `match` yields
        // `!`, which coerces to anything the binding's uses ask for.
        Ok(joined.unwrap_or(LocalType::Error(None)))
    }

    // One arm body's contribution to the literal join: a literal tail
    // joins; a `return`/`break`/`continue` body or a block that diverges
    // contributes no site but still checks in place; a block whose tail
    // survives a diverging statement keeps the tail's site (`{ return 1
    // 2 }` still joins `2`).
    fn join_literal_arm_site(
        &mut self,
        expression: &'hir Expr<'hir>,
        joined: &mut Option<LocalType>,
    ) -> Result<(), ()> {
        match expression.kind {
            ExprKind::Return(..) | ExprKind::Break { .. } | ExprKind::Continue { .. } => {
                self.check_expr_stmt(expression)
            }
            ExprKind::Block(block) => self.join_literal_branch_site(block, joined),
            ExprKind::If { cond, then, els } => self.join_literal_if_chain(cond, then, els, joined),
            // A concrete-typed path — an enum payload binding or an
            // annotated local — contributes its type to the join:
            // `match e { E.A(x) => x, E.B => 0 }` types the join `I32`
            // and range-checks the literal arms against it.
            ExprKind::Path(_) => {
                let LocalType::Concrete(prim) = self.check_local_path(expression)? else {
                    return Err(());
                };
                self.join_concrete_site(prim, joined)
            }
            // A signed direct call contributes its output type like a
            // concrete path: `match v { 0 => one(), _ => 2 }` types the
            // join `I32` and range-checks the literal arms against it.
            ExprKind::Call { base: None, .. } => {
                let LocalType::Concrete(prim) = self.check_direct_call(expression)? else {
                    return Err(());
                };
                self.join_concrete_site(prim, joined)
            }
            // An arithmetic or bitwise branch whose operands fix its
            // type contributes that type like a concrete path: `let v
            // = if c { a.x - b.x } else { 0 }` types the subtraction
            // `I32` through the shared operand checker — the type is
            // fixed by the operands, no inference guidance needed — so
            // the join fixes and literal branches range-check against
            // it. Operand trees that leave the result's literal
            // variable unresolved (`1 + 2` without a concrete anchor)
            // stay gated exactly like literal-only joins of wider
            // shapes do today.
            ExprKind::Binary(operator, left, right)
                if matches!(
                    operator,
                    BinOp::Add
                        | BinOp::Sub
                        | BinOp::Mul
                        | BinOp::Div
                        | BinOp::Rem
                        | BinOp::WrapAdd
                        | BinOp::WrapSub
                        | BinOp::WrapMul
                        | BinOp::BitAnd
                        | BinOp::BitOr
                        | BinOp::BitXor
                ) =>
            {
                let local_type = if matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
                {
                    self.check_bitwise(operator, left, right, expression.hir_id)?
                } else {
                    self.check_arithmetic(operator, left, right, expression.hir_id)?
                };
                let LocalType::Concrete(prim) = local_type else {
                    return Err(());
                };
                self.record_expression_type(expression.hir_id, local_type);
                self.join_concrete_site(prim, joined)
            }
            // A comparison or logical branch types `Bool` through the
            // shared operand checkers — the result is fixed by the
            // operators themselves, no inference guidance needed — so
            // `let v = if c { x > 0 } else { false }` joins `Bool` and
            // the literal branches check against it exactly like they
            // do against a `Bool` path branch.
            ExprKind::Binary(
                operator @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge),
                left,
                right,
            ) => {
                let local_type = self.check_comparison(operator, left, right)?;
                let LocalType::Concrete(prim) = local_type else {
                    return Err(());
                };
                self.record_expression_type(expression.hir_id, local_type);
                self.join_concrete_site(prim, joined)
            }
            ExprKind::Binary(operator @ (BinOp::And | BinOp::Or), left, right) => {
                let local_type = self.check_logical(operator, left, right)?;
                let LocalType::Concrete(prim) = local_type else {
                    return Err(());
                };
                self.record_expression_type(expression.hir_id, local_type);
                self.join_concrete_site(prim, joined)
            }
            // A `not` branch types `Bool` through the same operand
            // walk the condition positions use — `let v = if c { not x
            // } else { false }` joins like the binary logical spellings.
            ExprKind::Unary(UnOp::Not, operand) => {
                let operand_type = self.check_logical_operand(operand)?;
                self.check_logical_operand_type(operand, operand_type)?;
                self.record_expression_type(expression.hir_id, LocalType::Concrete(PrimTy::Bool));
                self.join_concrete_site(PrimTy::Bool, joined)
            }
            // An indexed or tuple-projection branch contributes its
            // element type like a concrete path: the projection's type
            // is fixed by the container, so `let v = if c { xs[0] }
            // else { 2 }` joins `I32` and range-checks the literal
            // branches against it exactly like a path branch does.
            ExprKind::Index(base, index) => {
                let local_type = self.check_builtin_index(base, index)?;
                self.record_expression_type(expression.hir_id, local_type);
                let LocalType::Concrete(prim) = local_type else {
                    return Err(());
                };
                self.join_concrete_site(prim, joined)
            }
            ExprKind::TupleField { base, index } => {
                let local_type =
                    self.check_tuple_field_projection(base, index, expression.hir_id)?;
                self.record_expression_type(expression.hir_id, local_type);
                let LocalType::Concrete(prim) = local_type else {
                    return Err(());
                };
                self.join_concrete_site(prim, joined)
            }
            // A primitive record-field projection contributes its
            // keyed leaf type like a concrete path: `let v = if c {
            // a.x } else { 0 }` joins `I32` and range-checks the
            // literal branches against it — the same contribution the
            // projection makes in every other value position.
            ExprKind::Field { .. } => {
                let Some(prim) = self
                    .input
                    .self_field_projections
                    .and_then(|fields| fields.get(&expression.hir_id))
                    .copied()
                else {
                    return Err(());
                };
                self.record_expression_type(expression.hir_id, LocalType::Concrete(prim));
                self.join_concrete_site(prim, joined)
            }
            _ => self.join_literal_site(expression, joined),
        }
    }

    /// A concrete-typed contribution to a literal join: the first such
    /// site fixes the join; a pending literal group resolves against it
    /// (range-checking every accumulated literal); a matching concrete
    /// join accepts more of the same type. Differing concrete types and
    /// non-primitive locals gate — the mismatch diagnostic needs the
    //  join's type display and is a later slice.
    fn join_concrete_site(
        &mut self,
        prim: sai_resolve::prelude::PrimTy,
        joined: &mut Option<LocalType>,
    ) -> Result<(), ()> {
        match joined {
            None => {
                *joined = Some(LocalType::Concrete(prim));
                Ok(())
            }
            Some(LocalType::LiteralVariable(id)) => {
                let id = *id;
                self.resolve_literal_variable(id, prim)?;
                *joined = Some(LocalType::Concrete(prim));
                Ok(())
            }
            Some(LocalType::Concrete(existing)) if *existing == prim => Ok(()),
            _ => Err(()),
        }
    }

    /// Nested and chained `if`s in a literal join: every branch
    /// contributes its sites to the same shared variable. An `if`
    /// without `else` is `()`-typed (spec 6.14.1), so it can never join
    /// a literal group and gates.
    fn join_literal_if_chain(
        &mut self,
        condition: &'hir Expr<'hir>,
        then: &'hir Block<'hir>,
        els: Option<&'hir Expr<'hir>>,
        joined: &mut Option<LocalType>,
    ) -> Result<(), ()> {
        let Some(els) = els else {
            return Err(());
        };
        self.check_if_condition(condition)?;
        self.join_literal_branch_site(then, joined)?;
        match els.kind {
            ExprKind::Block(else_block) => self.join_literal_branch_site(else_block, joined),
            ExprKind::If { cond, then, els } => self.join_literal_if_chain(cond, then, els, joined),
            _ => Err(()),
        }
    }

    // A block-shaped join site: statements check in place (a `let`
    // before a `return` still checks); the tail joins like an arm
    // body, and a tail-less block contributes no site only when it
    // diverges.
    fn join_literal_branch_site(
        &mut self,
        block: &'hir Block<'hir>,
        joined: &mut Option<LocalType>,
    ) -> Result<(), ()> {
        if block.safety != Safety::Safe {
            return Err(());
        }
        for stmt in block.stmts {
            self.check_stmt(stmt)?;
        }
        match block.tail {
            Some(tail) => self.join_literal_arm_site(tail, joined),
            None if block.stmts.iter().any(|stmt| Self::stmt_diverges(stmt)) => Ok(()),
            None => Err(()),
        }
    }

    fn stmt_diverges(stmt: &Stmt<'hir>) -> bool {
        matches!(
            stmt.kind,
            StmtKind::Expr(expression)
                if matches!(
                    expression.kind,
                    ExprKind::Return(..) | ExprKind::Break { .. } | ExprKind::Continue { .. }
                )
        )
    }

    /// Joins one literal tail into the shared literal variable: the first
    /// site creates it, a second site joins through the additional-site
    /// machinery, and further sites merge into the group (kind mismatches
    /// still gate). Concrete literal kinds (`Bool`/`Byte`/`Char`) gate —
    /// branch tails must agree on one concrete type, which the shared
    /// literal-variable machinery does not express yet.
    fn join_literal_site(
        &mut self,
        expression: &'hir Expr<'hir>,
        joined: &mut Option<LocalType>,
    ) -> Result<(), ()> {
        let ExprKind::Lit(literal) = expression.kind else {
            return Err(());
        };
        let Some(kind) = primitive_literal_kind(literal) else {
            return Err(());
        };
        match joined {
            None => {
                match self.local_type_for_unannotated_literal(literal, kind, expression.hir_id) {
                    local @ LocalType::LiteralVariable(_) => *joined = Some(local),
                    // Bool/byte/char literals carry their type — they
                    // seed the join concrete like a typed path site, so
                    // `E.B => false` joins in either arm order.
                    local @ LocalType::Concrete(_) => *joined = Some(local),
                    _ => return Err(()),
                }
            }
            Some(LocalType::LiteralVariable(id)) => match kind {
                PrimitiveLiteralKind::Integer => {
                    self.add_integer_literal_constraint(*id, literal, expression.hir_id)?;
                }
                PrimitiveLiteralKind::FloatingPoint => {
                    self.add_float_literal_constraint(*id, literal, expression.hir_id)?;
                }
                _ => return Err(()),
            },
            // The join is already fixed concrete (a payload path or an
            // annotated local contributed its type): the literal must
            // fit that type — validate it through a fresh variable
            // resolved immediately, so out-of-range literals report
            // `LITERAL_OUT_OF_RANGE` like any constraint site.
            Some(LocalType::Concrete(prim)) => {
                let prim = *prim;
                match self.local_type_for_unannotated_literal(literal, kind, expression.hir_id) {
                    LocalType::LiteralVariable(id) => {
                        self.resolve_literal_variable(id, prim)?;
                    }
                    LocalType::Concrete(found) if found == prim => {}
                    _ => return Err(()),
                }
            }
            _ => return Err(()),
        }
        Ok(())
    }

    fn check_if_condition(&mut self, condition: &'hir Expr<'hir>) -> Result<(), ()> {
        self.validate_projection_bases_in(condition)?;
        let local_type = match condition.kind {
            ExprKind::Path(_) => self.check_local_path(condition)?,
            // A known self field in condition position — `if self.flag` —
            // reads its declared type like a local path; the shared tail
            // applies the `Bool` requirement below.
            ExprKind::Field { .. } => LocalType::Concrete(
                self.input
                    .self_field_projections
                    .and_then(|fields| fields.get(&condition.hir_id))
                    .copied()
                    .ok_or(())?,
            ),
            // A `Bool` call in condition position — `if is_ready()` or
            // `if s.is_empty()` — types like the operand-position call.
            ExprKind::Call { .. } => self.check_direct_call(condition)?,
            // `not e` conditions admit the same operand-position logical
            // shapes as `let x = not e` — `not not`, `not true`, and nested
            // `and`/`or`/comparison operands recurse in source order.
            ExprKind::Unary(UnOp::Not, operand) => {
                let operand_type = self.check_logical_operand(operand)?;
                self.check_logical_operand_type(operand, operand_type)?;
                LocalType::Concrete(PrimTy::Bool)
            }
            ExprKind::Binary(operator, left, right)
                if matches!(operator, BinOp::And | BinOp::Or) =>
            {
                self.check_logical(operator, left, right)?
            }
            ExprKind::Binary(operator, left, right)
                if matches!(
                    operator,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) =>
            {
                self.check_comparison(operator, left, right)?
            }
            // An indexed condition — `if xs[0]` — types through the
            // builtin indexing rule exactly like an operand-position
            // index; the shared tail applies the `Bool` requirement, so
            // non-`Bool` elements mismatch there.
            ExprKind::Index(base, index) => self.check_builtin_index(base, index)?,
            // A tuple-projection condition — `if pair.1` — types
            // through the same projection walk value positions use;
            // the shared tail applies the `Bool` requirement exactly
            // like the indexed case above.
            ExprKind::TupleField { base, index } => {
                self.check_tuple_field_projection(base, index, condition.hir_id)?
            }
            ExprKind::Lit(Lit::Bool(_)) => LocalType::Concrete(PrimTy::Bool),
            // A non-`Bool` literal in condition position can never hold —
            // sai has no truthiness coercion — so `if 1`/`while 'a'` is a
            // type error rather than an unsupported shape.
            ExprKind::Lit(literal) => {
                if let Some(found) = primitive_literal_kind(literal) {
                    self.errors.push(PrimitiveBodyError {
                        node: condition.hir_id,
                        kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                            expected: PrimTy::Bool,
                            found,
                        },
                    });
                    self.record_expression_type(
                        condition.hir_id,
                        LocalType::Concrete(PrimTy::Bool),
                    );
                    return Ok(());
                }
                // `Str`/`Slice<Byte>` literals mismatch `Bool` as scalars.
                self.errors.push(PrimitiveBodyError {
                    node: condition.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarLiteralTypeMismatch {
                        expected: ScalarType::Primitive(PrimTy::Bool),
                        found: scalar_literal_kind(literal),
                    },
                });
                self.record_expression_type(condition.hir_id, LocalType::Concrete(PrimTy::Bool));
                return Ok(());
            }
            _ => return Err(()),
        };
        match local_type {
            LocalType::Concrete(PrimTy::Bool) => {
                self.record_expression_type(condition.hir_id, local_type);
                Ok(())
            }
            LocalType::Concrete(found) => {
                self.errors.push(PrimitiveBodyError {
                    node: condition.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: PrimTy::Bool,
                        found,
                    },
                });
                Ok(())
            }
            LocalType::Str => {
                self.errors.push(PrimitiveBodyError {
                    node: condition.hir_id,
                    kind: PrimitiveBodyErrorKind::ScalarTypeMismatch {
                        expected: ScalarType::Primitive(PrimTy::Bool),
                        found: ScalarType::Str,
                    },
                });
                Ok(())
            }
            // A `!`-valued condition (an all-diverging `match`/`if`
            // stored as `Error(None)`) coerces to `Bool`.
            LocalType::Error(None) => Ok(()),
            // A literal-inference variable is integer- or float-family and
            // can never resolve to `Bool` (spec 6.3), so `while x` on
            // `var x = 1` mismatches no matter the final integer type.
            LocalType::LiteralVariable(id) | LocalType::ErrorLiteralVariable(id) => {
                let Some(variable) = self.literal_variables.get(id) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node: condition.hir_id,
                    kind: PrimitiveBodyErrorKind::LiteralTypeMismatch {
                        expected: PrimTy::Bool,
                        found: variable.kind,
                    },
                });
                Ok(())
            }
            // A composite condition can never hold — sai has no
            // truthiness coercion — so `if t` on a tuple or array is a
            // type error naming the composite type, not a gate.
            // Nominal conditions stay gated with the nominal display
            // frontier.
            LocalType::Composite(_) => {
                let Some(tree) = self.composite_shape_tree(local_type) else {
                    return Err(());
                };
                self.errors.push(PrimitiveBodyError {
                    node: condition.hir_id,
                    kind: PrimitiveBodyErrorKind::CompositeValueTypeMismatch {
                        expected: ScalarType::Primitive(PrimTy::Bool),
                        found: tree,
                    },
                });
                Ok(())
            }
            // A nominal condition can never hold either — same certain
            // mismatch naming the record or enum type.
            LocalType::Nominal(def) => {
                self.errors.push(PrimitiveBodyError {
                    node: condition.hir_id,
                    kind: PrimitiveBodyErrorKind::NominalValueTypeMismatch {
                        expected: ScalarType::Primitive(PrimTy::Bool),
                        found: def,
                    },
                });
                Ok(())
            }
            _ => Err(()),
        }
    }

    // A record construction call: every argument naming a known field
    // checks its initializer against the field's primitive type.
    // Structural errors — duplicate, unknown, missing, or unnamed
    // fields — are diagnosed driver-side, so unknown names simply skip
    // their check here and punning resolves the field from the path.
    /// One constructor argument checked against its leaf type:
    /// primitives coerce, `Str` follows the string initializer rules,
    /// and nominal leaves initialize with a nested construction, a
    /// same-type path, or a unit variant of the same enum — the nested
    /// call carries its own constructor or variant site, so the funnel
    /// checks its fields recursively. Mismatches gate rather than
    /// misdiagnose: their diagnostic needs nominal type display, a
    /// later slice.
    /// Intern a constructor leaf into the kernel's inference
    /// representation: scalars carry their direct local types, composite
    /// leaves intern into the composite arena element-wise. Tuple leaves
    /// recurse, so a nested shape admitted by a later slice keeps its
    /// structure; the scan currently admits flat scalar elements only.
    fn intern_constructor_leaf(&mut self, leaf: &ConstructorFieldType) -> LocalType {
        match leaf {
            ConstructorFieldType::Primitive(primitive) => LocalType::Concrete(*primitive),
            ConstructorFieldType::Str => LocalType::Str,
            ConstructorFieldType::Record(def) => LocalType::Nominal(*def),
            ConstructorFieldType::Unit => {
                let index = self.composite_types.len();
                self.composite_types.push(CompositeType::Tuple(Vec::new()));
                LocalType::Composite(index)
            }
            ConstructorFieldType::Array { elem, len } => {
                let elem_type = self.intern_constructor_leaf(elem);
                let index = self.composite_types.len();
                self.composite_types.push(CompositeType::Array {
                    elem: elem_type,
                    len: *len,
                });
                LocalType::Composite(index)
            }
            ConstructorFieldType::Tuple(elements) => {
                let element_types = elements
                    .iter()
                    .map(|element| self.intern_constructor_leaf(element))
                    .collect::<Vec<_>>();
                let index = self.composite_types.len();
                self.composite_types
                    .push(CompositeType::Tuple(element_types));
                LocalType::Composite(index)
            }
        }
    }

    fn check_constructor_leaf(
        &mut self,
        expr: &'hir Expr<'hir>,
        expected: &ConstructorFieldType,
    ) -> Result<(), ()> {
        match expected {
            ConstructorFieldType::Array { .. } | ConstructorFieldType::Tuple(_) => {
                let local_type = self.intern_constructor_leaf(expected);
                self.check_value_against_local_type(expr, local_type)
            }
            ConstructorFieldType::Primitive(primitive) => {
                self.check_expr_expected(expr, *primitive)
            }
            // The unit literal is the only unit value — it trivially
            // satisfies the leaf. Anything else either is a certain
            // mismatch whose diagnostic needs unit display (a later
            // slice) or a unit-typed path this stage cannot produce —
            // both gate.
            ConstructorFieldType::Unit => {
                if matches!(expr.kind, ExprKind::Tuple(elements) if elements.is_empty()) {
                    self.record_expression_type(expr.hir_id, LocalType::Error(None));
                    Ok(())
                } else {
                    Err(())
                }
            }
            ConstructorFieldType::Str => {
                self.check_str_annotated_initializer(expr)?;
                Ok(())
            }
            ConstructorFieldType::Record(def) => {
                let mismatch = |this: &mut Self, operand: NominalMismatchOperand| {
                    this.errors.push(PrimitiveBodyError {
                        node: expr.hir_id,
                        kind: PrimitiveBodyErrorKind::NominalTypeMismatch {
                            expected: *def,
                            found: operand,
                        },
                    });
                };
                // A literal leaf never has a nominal type — certain
                // mismatch, diagnosed like the annotated-let positions.
                if let ExprKind::Lit(literal) = expr.kind {
                    let operand = match literal {
                        Lit::Int { .. } => {
                            NominalMismatchOperand::Literal(PrimitiveLiteralKind::Integer)
                        }
                        Lit::Float { .. } => {
                            NominalMismatchOperand::Literal(PrimitiveLiteralKind::FloatingPoint)
                        }
                        Lit::Bool(_) => NominalMismatchOperand::Literal(PrimitiveLiteralKind::Bool),
                        Lit::Byte(_) => NominalMismatchOperand::Literal(PrimitiveLiteralKind::Byte),
                        Lit::Char(_) => {
                            NominalMismatchOperand::Literal(PrimitiveLiteralKind::Character)
                        }
                        Lit::Str(_) | Lit::ByteStr(_) => {
                            NominalMismatchOperand::Scalar(ScalarType::Str)
                        }
                    };
                    mismatch(self, operand);
                    return Ok(());
                }
                let found = match expr.kind {
                    ExprKind::Call { .. } => self.check_direct_call(expr)?,
                    // Bare `None` in constructor-argument position is
                    // a unit-variant path: the scan registers it keyed
                    // by hir-id, so consult the variant table before
                    // falling back to local binding resolution.
                    ExprKind::Path(_) => {
                        match self
                            .input
                            .enum_unit_variant_sites
                            .and_then(|sites| sites.get(&expr.hir_id))
                        {
                            Some(variant_def) => LocalType::Nominal(*variant_def),
                            None => self.check_local_path(expr)?,
                        }
                    }
                    // `Badge(color: Color.Red, ..)` — a unit variant
                    // construction types as its enum's nominal
                    // identity like any other field expression.
                    ExprKind::Field { .. } => match self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&expr.hir_id))
                    {
                        Some(variant_def) => LocalType::Nominal(*variant_def),
                        // `Decision(quality: reading.quality)` — an
                        // enum-typed field projection reads its nominal
                        // identity through the scan's projection table
                        // exactly like a unit-variant construction does
                        // through the variant table.
                        None => match self
                            .input
                            .nominal_field_projections
                            .and_then(|sites| sites.get(&expr.hir_id))
                        {
                            Some(projection_def) => LocalType::Nominal(*projection_def),
                            None => return Err(()),
                        },
                    },
                    _ => return Err(()),
                };
                if found == LocalType::Nominal(*def) {
                    return Ok(());
                }
                // The leaf typed exactly as something else — a certain
                // mismatch. Inference variables and composites fall out
                // of the conversion and keep gating.
                let operand = match found {
                    LocalType::Nominal(other) => NominalMismatchOperand::Nominal(other),
                    LocalType::Concrete(primitive) => {
                        NominalMismatchOperand::Scalar(ScalarType::Primitive(primitive))
                    }
                    LocalType::Str => NominalMismatchOperand::Scalar(ScalarType::Str),
                    _ => return Err(()),
                };
                mismatch(self, operand);
                Ok(())
            }
        }
    }

    fn check_record_constructor_call(
        &mut self,
        args: &[sai_hir::expressions::Arg<'hir>],
        base: Option<&Expr<'hir>>,
        site: &RecordConstructorSite,
    ) -> Result<LocalType, ()> {
        // A functional-update base must be a same-record value (spec
        // 6.18.1). This slice covers path bases — copies and
        // parameters of the record type; other base expressions stay
        // gated rather than misdiagnosed.
        if let Some(base_expr) = base {
            let ExprKind::Path(path) = base_expr.kind else {
                return Err(());
            };
            if path.root != PathRoot::Plain || path.segments.len() != 1 {
                return Err(());
            }
            match self.check_local_path(base_expr)? {
                LocalType::Nominal(def) if def == site.def => {}
                _ => return Err(()),
            }
        }
        for argument in args {
            let field_sym = if let Some(name) = argument.name {
                Some(name.sym)
            } else if let ExprKind::Path(path) = argument.expr.kind {
                if path.root == PathRoot::Plain
                    && path.segments.len() == 1
                    && path.segments[0].args.is_none()
                {
                    Some(path.segments[0].name.sym)
                } else {
                    None
                }
            } else {
                None
            };
            let Some(field_sym) = field_sym else {
                continue;
            };
            let Some((_, expected)) = site.fields.iter().find(|(name, _)| *name == field_sym)
            else {
                continue;
            };
            self.check_constructor_leaf(argument.expr, expected)?;
        }
        Ok(LocalType::Nominal(site.def))
    }

    /// Validate the base chain of driver-registered projections once,
    /// eagerly: a call base checks its arguments through the same
    /// constructor/signature path direct calls use, and a chained
    /// projection base recurses. Unsupported base shapes return early
    /// without diagnostics — their own positions gate them.
    /// Validate the base chains of driver-registered projections found
    /// in a subtree, exactly when the checker reaches that subtree:
    /// statement subtrees validate at statement entry and tail subtrees
    /// when the block's tail check begins, so every base argument
    /// checks with the bindings and inference state of its source
    /// position — never earlier (unknown bindings) and never after
    /// literals lock.
    fn validate_projection_bases_in(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        self.validate_projection_bases_in_mode(expression, false)
    }

    fn validate_projection_bases_in_mode(
        &mut self,
        expression: &Expr<'hir>,
        deep: bool,
    ) -> Result<(), ()> {
        let mut projection_ids: Vec<HirId> = Vec::new();
        if let Some(fields) = self.input.self_field_projections {
            projection_ids.extend(fields.keys().copied());
        }
        if let Some(fields) = self.input.nominal_field_projections {
            projection_ids.extend(fields.keys().copied());
        }
        // Composite-valued field projections are scan keys too: copying
        // `s.sites[i].vals` or `.pair` must not skip validation of `i`
        // merely because the leaf is not itself a scalar projection.
        if let Some(fields) = self.input.array_field_projections {
            projection_ids.extend(fields.keys().copied());
        }
        if let Some(fields) = self.input.tuple_field_projections {
            projection_ids.extend(fields.keys().copied());
        }
        if let Some(fields) = self.input.str_self_field_projections {
            projection_ids.extend(fields.keys().copied());
        }
        if projection_ids.is_empty() {
            return Ok(());
        }
        let mut nodes = HashMap::new();
        if deep {
            collect_primitive_expression_nodes(expression, &mut nodes);
        } else {
            collect_primitive_expression_nodes_shallow(expression, &mut nodes);
        }
        for hir_id in projection_ids {
            if self.validated_projection_bases.contains(&hir_id) || !nodes.contains_key(&hir_id) {
                continue;
            }
            self.validated_projection_bases.insert(hir_id);
            let Some(projection) = self.expression_nodes.get(&hir_id).copied() else {
                continue;
            };
            // A base chain that fails validation is never checked at
            // all — the kernel does not descend into projection bases —
            // so accepting the body would silently admit unchecked
            // call arguments. Validation failure is fatal instead.
            self.check_projection_base_chain(&projection)?;
        }
        Ok(())
    }

    fn validate_projection_bases_in_stmt(&mut self, stmt: &Stmt<'hir>) -> Result<(), ()> {
        match stmt.kind {
            StmtKind::Let { init, .. } | StmtKind::Expr(init) => {
                self.validate_projection_bases_in(init)
            }
            StmtKind::Assert { cond, msg, .. } => {
                self.validate_projection_bases_in(cond)?;
                if let Some(msg) = msg {
                    self.validate_projection_bases_in(msg)?;
                }
                Ok(())
            }
            StmtKind::Assign { lhs, rhs } | StmtKind::AssignOp { lhs, rhs, .. } => {
                self.validate_projection_bases_in(lhs)?;
                self.validate_projection_bases_in(rhs)?;
                Ok(())
            }
        }
    }

    fn check_projection_base_chain(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        let ExprKind::Field { base, .. } = expression.kind else {
            return Ok(());
        };
        match base.kind {
            ExprKind::Call { .. } => {
                self.check_direct_call(base)?;
            }
            // An indexed projection base — `s.sites[i]` in
            // `s.sites[i].id` — is not just a type-keying artifact:
            // its index operand must satisfy builtin indexing exactly
            // like the same expression in a value position. The scan
            // keys the outer projection without descending here, so
            // validation is the only place this constraint is checked.
            ExprKind::Index(array, index) => {
                self.check_builtin_index(array, index)?;
                // The indexing walk types an array-typed field base from
                // its scan key without re-walking that field's own base.
                // Recurse so `make().sites[i].id` still validates the
                // call inside the projection chain.
                self.check_projection_base_chain(array)?;
            }
            ExprKind::Field { .. } => self.check_projection_base_chain(base)?,
            _ => {}
        }
        Ok(())
    }

    /// The interior of a method call's receiver expression: local
    /// paths carry nothing to check; constructor, method, and
    /// function calls check through the shared direct-call entry
    /// (which recurses into receiver interiors of its own); a
    /// projection receiver recurses into its base chain so a
    /// constructor mid-chain (`N(v: 1).inner.get()`) is still
    /// reached. Anything else gates.
    fn check_method_receiver_interior(&mut self, base: &'hir Expr<'hir>) -> Result<(), ()> {
        match base.kind {
            // Paths and literals carry no interior to check — a
            // literal receiver (`"a".len()`) validates by construction.
            ExprKind::Path(_) | ExprKind::Lit(_) => Ok(()),
            ExprKind::Call { .. } => self.check_direct_call(base).map(|_| ()),
            // An indexed receiver validates its array base and index
            // through the same builtin indexing walk value positions use.
            ExprKind::Index(base, index) => self.check_builtin_index(base, index).map(|_| ()),
            ExprKind::Field { .. } => {
                let ExprKind::Field { base: inner, .. } = base.kind else {
                    return Err(());
                };
                self.check_method_receiver_interior(inner)
            }
            _ => Err(()),
        }
    }

    /// The non-generic inherent methods of the integer types that
    /// stage 0 admits (spec 16.5 prelude, §16.8): arithmetic and bit
    /// operations with `Self`/`Bool`/`U32` shapes. `Option`-returning
    /// checked forms and tuple-returning overflowing forms stay gated
    /// with the generic-`Option` and composite-output slices; `max`,
    /// `min` and `clamp` are `Ord` trait methods, not inherent, and
    /// gate with the trait-method slice. Returns `(parameters,
    /// output)` — a unit-length parameter vec means a receiver-only
    /// call. Signed-only methods return `None` for unsigned receivers.
    fn integer_method_signature(prim: PrimTy, name: &str) -> Option<(Vec<PrimTy>, PrimTy)> {
        let integer = matches!(
            prim,
            PrimTy::I8
                | PrimTy::I16
                | PrimTy::I32
                | PrimTy::I64
                | PrimTy::U8
                | PrimTy::U16
                | PrimTy::U32
                | PrimTy::U64
                | PrimTy::ISize
                | PrimTy::USize
        );
        if !integer {
            return None;
        }
        let signed = matches!(
            prim,
            PrimTy::I8 | PrimTy::I16 | PrimTy::I32 | PrimTy::I64 | PrimTy::ISize
        );
        let self_arity_one = |inner: &str| {
            matches!(
                inner,
                "wrapping_add"
                    | "wrapping_sub"
                    | "wrapping_mul"
                    | "wrapping_div"
                    | "wrapping_rem"
                    | "saturating_add"
                    | "saturating_sub"
                    | "saturating_mul"
                    | "div_euclid"
                    | "rem_euclid"
            )
        };
        let u32_arity_one = |inner: &str| {
            matches!(
                inner,
                "wrapping_shl" | "wrapping_shr" | "pow" | "rotate_left" | "rotate_right"
            )
        };
        if self_arity_one(name) {
            return Some((vec![prim], prim));
        }
        if u32_arity_one(name) {
            return Some((vec![PrimTy::U32], prim));
        }
        match name {
            "wrapping_neg" | "swap_bytes" | "reverse_bits" => Some((vec![], prim)),
            "count_ones" | "count_zeros" | "leading_zeros" | "trailing_zeros" => {
                Some((vec![], PrimTy::U32))
            }
            "abs" | "signum" | "wrapping_abs" if signed => Some((vec![], prim)),
            // `unsigned_abs`/`abs_diff` yield the unsigned peer of the
            // same width — `U32` for `I32`, `USize` for `ISize` (spec
            // §16.8.2).
            "unsigned_abs" if signed => Some((
                vec![],
                match prim {
                    PrimTy::I8 => PrimTy::U8,
                    PrimTy::I16 => PrimTy::U16,
                    PrimTy::I32 => PrimTy::U32,
                    PrimTy::I64 => PrimTy::U64,
                    _ => PrimTy::USize,
                },
            )),
            "abs_diff" if signed => Some((
                vec![prim],
                match prim {
                    PrimTy::I8 => PrimTy::U8,
                    PrimTy::I16 => PrimTy::U16,
                    PrimTy::I32 => PrimTy::U32,
                    PrimTy::I64 => PrimTy::U64,
                    _ => PrimTy::USize,
                },
            )),
            "is_negative" | "is_positive" if signed => Some((vec![], PrimTy::Bool)),
            "is_power_of_two" if !signed => Some((vec![], PrimTy::Bool)),
            _ => None,
        }
    }

    /// The non-generic inherent methods of the float types (spec
    /// §16.8.4), keyed like the integer table. `min`/`max`/`clamp` are
    /// inherent here — unlike the integer types, whose ordering methods
    /// are `Ord` trait methods — because floats have no `Ord`. Generic
    /// conversions (`trunc_to`, `checked_trunc_to`), `total_cmp`'s
    /// `Ordering` output, and the `parse`/`from_bits` assoc functions
    /// stay outside the table.
    fn float_method_signature(prim: PrimTy, name: &str) -> Option<(Vec<PrimTy>, PrimTy)> {
        if !matches!(prim, PrimTy::F32 | PrimTy::F64) {
            return None;
        }
        if matches!(
            name,
            "abs"
                | "signum"
                | "floor"
                | "ceil"
                | "trunc"
                | "round"
                | "round_ties_even"
                | "fract"
                | "sqrt"
        ) {
            return Some((vec![], prim));
        }
        if matches!(name, "copysign" | "min" | "max" | "rem") {
            return Some((vec![prim], prim));
        }
        if name == "clamp" {
            return Some((vec![prim, prim], prim));
        }
        if matches!(
            name,
            "is_nan"
                | "is_infinite"
                | "is_finite"
                | "is_normal"
                | "is_subnormal"
                | "is_sign_negative"
                | "is_sign_positive"
        ) {
            return Some((vec![], PrimTy::Bool));
        }
        if name == "to_bits" {
            return Some((
                vec![],
                match prim {
                    PrimTy::F32 => PrimTy::U32,
                    _ => PrimTy::U64,
                },
            ));
        }
        match (prim, name) {
            (PrimTy::F64, "to_f32") => Some((vec![], PrimTy::F32)),
            (PrimTy::F32, "to_f64") => Some((vec![], PrimTy::F64)),
            _ => None,
        }
    }

    /// The lossless integer/float conversion sources of `T.from(x)`
    /// (spec §16.8.5): each row lists exactly the source types with a
    /// `From` impl for the target — there is no reflexive impl, so a
    /// same-type argument never qualifies.
    fn lossless_from_sources(target: PrimTy) -> &'static [PrimTy] {
        match target {
            PrimTy::I16 => &[PrimTy::I8, PrimTy::U8],
            PrimTy::I32 => &[PrimTy::I8, PrimTy::I16, PrimTy::U8, PrimTy::U16],
            PrimTy::I64 => &[
                PrimTy::I8,
                PrimTy::I16,
                PrimTy::I32,
                PrimTy::ISize,
                PrimTy::U8,
                PrimTy::U16,
                PrimTy::U32,
            ],
            PrimTy::ISize => &[
                PrimTy::I8,
                PrimTy::I16,
                PrimTy::I32,
                PrimTy::U8,
                PrimTy::U16,
            ],
            PrimTy::U16 => &[PrimTy::U8, PrimTy::Byte],
            PrimTy::U32 => &[PrimTy::U8, PrimTy::U16, PrimTy::Char, PrimTy::Byte],
            PrimTy::U64 => &[
                PrimTy::U8,
                PrimTy::U16,
                PrimTy::U32,
                PrimTy::USize,
                PrimTy::Byte,
            ],
            PrimTy::USize => &[PrimTy::U8, PrimTy::U16, PrimTy::U32, PrimTy::Byte],
            PrimTy::U8 => &[PrimTy::Byte],
            PrimTy::Byte => &[PrimTy::U8],
            PrimTy::F32 => &[PrimTy::I8, PrimTy::I16, PrimTy::U8, PrimTy::U16],
            PrimTy::F64 => &[
                PrimTy::F32,
                PrimTy::I8,
                PrimTy::I16,
                PrimTy::I32,
                PrimTy::U8,
                PrimTy::U16,
                PrimTy::U32,
            ],
            _ => &[],
        }
    }

    /// A primitive type name spelled as the root of an assoc-function
    /// callee path — `U64.from(x)` roots at the single-segment path
    /// `U64`. Returns the primitive type the segment spells.
    fn primitive_type_name_segment(text: &str) -> Option<PrimTy> {
        Some(match text {
            "I8" => PrimTy::I8,
            "I16" => PrimTy::I16,
            "I32" => PrimTy::I32,
            "I64" => PrimTy::I64,
            "ISize" => PrimTy::ISize,
            "U8" => PrimTy::U8,
            "U16" => PrimTy::U16,
            "U32" => PrimTy::U32,
            "U64" => PrimTy::U64,
            "USize" => PrimTy::USize,
            "Byte" => PrimTy::Byte,
            "Char" => PrimTy::Char,
            "F32" => PrimTy::F32,
            "F64" => PrimTy::F64,
            _ => return None,
        })
    }

    /// The non-generic inherent methods of `Byte` and `Char` (spec
    /// §16.9.1) with primitive inputs and outputs — the ASCII
    /// classification and case-mapping families plus `Char.len_utf8`
    /// and `Char.is_whitespace`. `Option`-returning conversions,
    /// generic `Bool.then`/`then_some`, `encode_utf8`'s borrow
    /// semantics, and the `parse` assoc function stay outside.
    fn byte_char_method_signature(prim: PrimTy, name: &str) -> Option<(Vec<PrimTy>, PrimTy)> {
        if !matches!(prim, PrimTy::Byte | PrimTy::Char) {
            return None;
        }
        if matches!(
            name,
            "is_ascii"
                | "is_ascii_alphabetic"
                | "is_ascii_uppercase"
                | "is_ascii_lowercase"
                | "is_ascii_digit"
                | "is_ascii_hexdigit"
                | "is_ascii_alphanumeric"
                | "is_ascii_punctuation"
                | "is_ascii_graphic"
                | "is_ascii_control"
                | "is_ascii_whitespace"
        ) {
            return Some((vec![], PrimTy::Bool));
        }
        if matches!(name, "to_ascii_uppercase" | "to_ascii_lowercase") {
            return Some((vec![], prim));
        }
        if name == "eq_ignore_ascii_case" {
            return Some((vec![prim], PrimTy::Bool));
        }
        if prim == PrimTy::Char && name == "is_whitespace" {
            return Some((vec![], PrimTy::Bool));
        }
        if prim == PrimTy::Char && name == "len_utf8" {
            return Some((vec![], PrimTy::USize));
        }
        None
    }

    /// A primitive integer inherent method call — `x.wrapping_add(1)`
    /// (spec §16.8): the receiver types through the shared path walk
    /// and must be a concrete integer primitive, the builtin table keys
    /// the method, and the arguments check leaf-wise like a signed
    /// call's. Unknown methods on integer receivers report
    /// `METHOD_NOT_FOUND` — the receiver being a known integer means
    /// the method itself is what is missing.
    /// Types a builtin-method receiver. Paths type through the shared
    /// local-path walk; anything else — above all a nested method call
    /// in a chain like `x.abs().signum()` — types through the general
    /// expression path, which re-enters the builtin dispatch for the
    /// inner call. The chain bottoms out at a path or a literal-bearing
    /// expression, so the recursion is bounded by the expression tree.
    fn type_method_receiver(&mut self, receiver: &Expr<'hir>) -> Result<LocalType, ()> {
        match receiver.kind {
            ExprKind::Path(_) => self.check_local_path(receiver),
            // A method chain link — `x.abs()` in `x.abs().signum()` —
            // is itself a direct call: the dispatch re-enters this same
            // builtin path for it, bottoming out at the chain's root
            // path. Anything else stays outside the slice.
            ExprKind::Call { .. } => self.check_direct_call(receiver),
            // An indexed receiver — `ordered[position].unwrap()` —
            // types as the array's element through the same builtin
            // index walk value positions use: the corpus's dominant
            // `unwrap` receiver shape is exactly this.
            ExprKind::Index(base, index) => self.check_builtin_index(base, index),
            // A tuple-projection receiver — `pair.0.abs()` — types as
            // the tuple's element through the same projection walk
            // value positions use.
            ExprKind::TupleField { base, index } => {
                self.check_tuple_field_projection(base, index, receiver.hir_id)
            }
            // `policy.rules.len()` — an array-typed field projection
            // receiver interns its composite type exactly like the
            // initializer-position synthesis, so the builtin `len`
            // dispatch reads the same shape it would for a bound copy.
            ExprKind::Field { .. } => {
                let Some((elem, len)) = self
                    .input
                    .array_field_projections
                    .and_then(|fields| fields.get(&receiver.hir_id))
                    .cloned()
                else {
                    return Err(());
                };
                let elem_type = self.intern_constructor_leaf(&elem);
                let index = self.composite_types.len();
                self.composite_types.push(CompositeType::Array {
                    elem: elem_type,
                    len,
                });
                let local_type = LocalType::Composite(index);
                self.record_expression_type(receiver.hir_id, local_type);
                Ok(local_type)
            }
            _ => Err(()),
        }
    }

    fn check_integer_method_call(
        &mut self,
        expression: &Expr<'hir>,
        callee: &Expr<'hir>,
        receiver: &'hir Expr<'hir>,
        name: sai_hir::types::Name,
        args: &'hir [sai_hir::expressions::Arg<'hir>],
    ) -> Result<LocalType, ()> {
        let receiver_type = self.type_method_receiver(receiver)?;
        // An error-typed receiver — `x.nosuch()` in `x.nosuch().abs()`
        // — already reported its own diagnostic; propagate the recovery
        // instead of gating the chain over it.
        if matches!(receiver_type, LocalType::Error(_)) {
            return Ok(receiver_type);
        }
        let LocalType::Concrete(prim) = receiver_type else {
            return Err(());
        };
        let Some(method_name) = self.input.symbols.resolve(name.sym).ok() else {
            return Err(());
        };
        let is_integer = matches!(
            prim,
            PrimTy::I8
                | PrimTy::I16
                | PrimTy::I32
                | PrimTy::I64
                | PrimTy::U8
                | PrimTy::U16
                | PrimTy::U32
                | PrimTy::U64
                | PrimTy::ISize
                | PrimTy::USize
        );
        let is_float = matches!(prim, PrimTy::F32 | PrimTy::F64);
        // The integer `checked_*` family yields `Option<Self>` (spec
        // §16.8.2) — a nominal output the primitive tables cannot
        // represent, so the family validates through its own arity
        // discipline here and types as the core `Option` identity. The
        // receiver's type is the instantiation; the annotation-seeded
        // unique-instantiation machinery owns the payload typing.
        if is_integer {
            let signed = matches!(
                prim,
                PrimTy::I8 | PrimTy::I16 | PrimTy::I32 | PrimTy::I64 | PrimTy::ISize
            );
            let self_arity = matches!(
                &*method_name,
                "checked_add" | "checked_sub" | "checked_mul" | "checked_div" | "checked_rem"
            );
            let u32_arity = matches!(&*method_name, "checked_shl" | "checked_shr" | "checked_pow");
            // `checked_neg` exists for every integer type — unsigned
            // receivers simply yield `None` for every nonzero value.
            let nullary = matches!(&*method_name, "checked_neg")
                || (signed && matches!(&*method_name, "checked_abs"))
                || (!signed && matches!(&*method_name, "checked_next_power_of_two"));
            let parameters = if self_arity {
                Some(vec![prim])
            } else if u32_arity {
                Some(vec![PrimTy::U32])
            } else if nullary {
                Some(vec![])
            } else {
                None
            };
            if let Some(parameters) = parameters {
                let Some(option_def) = self.input.core_option_def else {
                    return Err(());
                };
                // Instantiation consistency: the output is
                // `Option<Self>` with `Self` the receiver's type, so a
                // body whose seeded `Option` leaf disagrees — `let r:
                // Option<I64> = x.checked_add(1)` with `x: I32` — can
                // never type. Gate it conservatively; accepting would
                // be unsound, and the instantiation-level diagnostic is
                // a later slice.
                if let Some(leaf) = self.input.core_option_primitive_leaf
                    && leaf != Some(prim)
                {
                    return Err(());
                }
                if args.len() != parameters.len() {
                    self.errors.push(PrimitiveBodyError {
                        node: expression.hir_id,
                        kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                            expected: parameters.len(),
                            found: args.len(),
                        },
                    });
                }
                for (argument, expected) in args.iter().zip(parameters.iter()) {
                    if argument.name.is_some() {
                        return Err(());
                    }
                    self.check_expr_expected(argument.expr, *expected)?;
                }
                self.record_expression_type(expression.hir_id, LocalType::Nominal(option_def));
                return Ok(LocalType::Nominal(option_def));
            }
        }
        // The `Byte`/`Char` conversion methods yield `Option` of a
        // fixed leaf type (spec §16.9.1): `to_ascii_char` is
        // `Option<Char>` on `Byte`, `to_ascii_byte` `Option<Byte>` on
        // `Char`, and `to_digit` `Option<U32>` — the leaf is fixed per
        // method rather than the receiver type, but the consistency
        // discipline is the same one `checked_*` uses.
        let byte_char_option: Option<(Vec<PrimTy>, PrimTy)> = match (prim, &*method_name) {
            (PrimTy::Byte, "to_ascii_char") => Some((vec![], PrimTy::Char)),
            (PrimTy::Char, "to_ascii_byte") => Some((vec![], PrimTy::Byte)),
            (PrimTy::Char, "to_digit") => Some((vec![PrimTy::U32], PrimTy::U32)),
            _ => None,
        };
        if let Some((parameters, leaf)) = byte_char_option {
            let Some(option_def) = self.input.core_option_def else {
                return Err(());
            };
            if let Some(body_leaf) = self.input.core_option_primitive_leaf
                && body_leaf != Some(leaf)
            {
                return Err(());
            }
            if args.len() != parameters.len() {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                        expected: parameters.len(),
                        found: args.len(),
                    },
                });
            }
            for (argument, expected) in args.iter().zip(parameters.iter()) {
                if argument.name.is_some() {
                    return Err(());
                }
                self.check_expr_expected(argument.expr, *expected)?;
            }
            self.record_expression_type(expression.hir_id, LocalType::Nominal(option_def));
            return Ok(LocalType::Nominal(option_def));
        }
        // `overflowing_add`/`sub`/`mul` yield `(Self, Bool)` (spec
        // §16.8.2) — a concrete composite output needing no
        // instantiation machinery: the tuple interns through the
        // shared composite arena like any tuple construction.
        if is_integer
            && matches!(
                &*method_name,
                "overflowing_add" | "overflowing_sub" | "overflowing_mul"
            )
        {
            if args.len() != 1 {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                        expected: 1,
                        found: args.len(),
                    },
                });
            }
            for argument in args.iter().take(1) {
                if argument.name.is_some() {
                    return Err(());
                }
                self.check_expr_expected(argument.expr, prim)?;
            }
            let shape = CompositeBindingShape::Tuple(vec![
                CompositeBindingShape::Primitive(prim),
                CompositeBindingShape::Primitive(PrimTy::Bool),
            ]);
            let local_type = intern_composite_shape(&shape, &mut self.composite_types);
            self.record_expression_type(expression.hir_id, local_type);
            return Ok(local_type);
        }
        let signature = Self::integer_method_signature(prim, &method_name)
            .or_else(|| Self::float_method_signature(prim, &method_name))
            .or_else(|| Self::byte_char_method_signature(prim, &method_name));
        let is_byte_char = matches!(prim, PrimTy::Byte | PrimTy::Char);
        let Some((parameters, output)) = signature else {
            if is_integer || is_float || is_byte_char {
                self.errors.push(PrimitiveBodyError {
                    node: callee.hir_id,
                    kind: PrimitiveBodyErrorKind::MethodNotFound,
                });
                return Ok(LocalType::Error(None));
            }
            return Err(());
        };
        if args.len() != parameters.len() {
            self.errors.push(PrimitiveBodyError {
                node: expression.hir_id,
                kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                    expected: parameters.len(),
                    found: args.len(),
                },
            });
        }
        for (argument, expected) in args.iter().zip(parameters.iter()) {
            if argument.name.is_some() {
                return Err(());
            }
            self.check_expr_expected(argument.expr, *expected)?;
        }
        self.record_expression_type(expression.hir_id, LocalType::Concrete(output));
        Ok(LocalType::Concrete(output))
    }

    fn check_direct_call(&mut self, expression: &Expr<'hir>) -> Result<LocalType, ()> {
        let ExprKind::Call { callee, args, base } = expression.kind else {
            return Err(());
        };
        if let Some((elem, len)) = self
            .input
            .array_filled_sites
            .and_then(|sites| sites.get(&expression.hir_id))
            .cloned()
        {
            if base.is_some() || args.len() != 1 || args[0].name.is_some() {
                return Err(());
            }
            let elem_type = self.intern_constructor_leaf(&elem);
            self.check_value_against_local_type(args[0].expr, elem_type)?;
            let index = self.composite_types.len();
            self.composite_types.push(CompositeType::Array {
                elem: elem_type,
                len,
            });
            let array_type = LocalType::Composite(index);
            self.record_expression_type(expression.hir_id, array_type);
            return Ok(array_type);
        }
        if let Some(site) = self
            .input
            .record_constructor_sites
            .and_then(|sites| sites.get(&expression.hir_id))
            .cloned()
        {
            return self.check_record_constructor_call(args, base, &site);
        }
        // `Shape.Circle(1)` — a tuple variant construction checks its
        // positional arguments against the payload types and types as
        // the enum's nominal identity. Arity mismatches stay gated:
        // their diagnostic needs enum display, a later slice.
        if let Some((def, payload)) = self
            .input
            .enum_tuple_variant_sites
            .and_then(|sites| sites.get(&expression.hir_id))
            .cloned()
        {
            if base.is_some() {
                return Err(());
            }
            // Arity mismatches diagnose like function calls and the
            // shared positional prefix still checks — the construction
            // itself recovers as the enum type.
            if args.len() != payload.len() {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                        expected: payload.len(),
                        found: args.len(),
                    },
                });
            }
            for (argument, expected) in args.iter().zip(payload.iter()) {
                if argument.name.is_some() {
                    return Err(());
                }
                self.check_constructor_leaf(argument.expr, expected)?;
            }
            return Ok(LocalType::Nominal(def));
        }
        // `Shape.Circle(radius: 1)` — a record variant construction
        // checks each named field's initializer leaf-wise. Structural
        // errors (duplicates, unknown or missing fields, unnamed
        // arguments) diagnosed scan-side; the kernel checks the
        // initializers it can key and types as the enum's nominal
        // identity.
        if let Some((def, fields)) = self
            .input
            .enum_record_variant_sites
            .and_then(|sites| sites.get(&expression.hir_id))
            .cloned()
        {
            if base.is_some() {
                return Err(());
            }
            self.check_record_variant_args(args, &fields)?;
            return Ok(LocalType::Nominal(def));
        }
        // `U64.from(x)` — a lossless conversion through the primitive
        // type's assoc function (spec §16.8.5): the callee is a field
        // whose base is a single-segment plain path spelling a
        // primitive type name and whose terminal segment is `from`.
        // The conversion table is exact — there is no reflexive impl,
        // so a same-type or narrowing argument gates.
        if let ExprKind::Field {
            base: type_base,
            name,
            args: None,
        } = callee.kind
            && let ExprKind::Path(path) = type_base.kind
            && path.root == PathRoot::Plain
            && path.segments.len() == 1
            && path.segments[0].args.is_none()
            && base.is_none()
            && args.len() == 1
            && args[0].name.is_none()
        {
            let segment = self.input.symbols.resolve(path.segments[0].name.sym).ok();
            let method = self.input.symbols.resolve(name.sym).ok();
            if let (Some(segment), Some(method)) = (segment, method)
                && method.as_ref() == "from"
                && let Some(target) = Self::primitive_type_name_segment(segment.as_ref())
                && !Self::lossless_from_sources(target).is_empty()
            {
                let sources = Self::lossless_from_sources(target);
                let argument = args[0].expr;
                if let Ok(LocalType::Concrete(source)) = self.check_operand_local_type(argument) {
                    if !sources.contains(&source) {
                        return Err(());
                    }
                } else {
                    return Err(());
                }
                self.record_expression_type(expression.hir_id, LocalType::Concrete(target));
                return Ok(LocalType::Concrete(target));
            }
        }
        // A method call — `x.wrapping_add(1)` — keys its callee as a
        // field expression: primitive integer receivers resolve through
        // the builtin inherent-method table. Other receivers fall
        // through to the signature-driven paths below — `Str` method
        // calls are keyed scan-side, and intercepting them here would
        // gate what the signatures already support.
        if let ExprKind::Field {
            base: receiver,
            name,
            args: None,
        } = callee.kind
            && args.is_empty()
            && self
                .input
                .symbols
                .resolve(name.sym)
                .is_ok_and(|method| &*method == "len")
        {
            if let Ok(LocalType::Composite(composite)) = self.type_method_receiver(receiver) {
                if matches!(
                    self.composite_types.get(composite),
                    Some(CompositeType::Array { .. })
                ) {
                    self.record_expression_type(
                        expression.hir_id,
                        LocalType::Concrete(PrimTy::USize),
                    );
                    return Ok(LocalType::Concrete(PrimTy::USize));
                }
            }
        }
        // `x.unwrap()` on a core `Option` receiver yields the payload
        // type (spec 16.7.1 — the `None` path panics, which typechecking
        // sees only as divergence). The payload leaf rides the body-wide
        // unique instantiation exactly like the integer `checked_*`
        // family's output does: mono-instantiation bodies carry one
        // primitive leaf, anything else stays gated with the
        // multi-instantiation slice. Over half the corpus's Option use
        // is this method.
        if let ExprKind::Field {
            base: receiver,
            name,
            args: None,
        } = callee.kind
            && args.is_empty()
            && self
                .input
                .symbols
                .resolve(name.sym)
                .is_ok_and(|method| &*method == "unwrap")
        {
            if let Ok(LocalType::Nominal(receiver_def)) = self.type_method_receiver(receiver) {
                if Some(receiver_def) == self.input.core_option_def {
                    if let Some(Some(payload)) = self.input.core_option_primitive_leaf {
                        self.record_expression_type(
                            expression.hir_id,
                            LocalType::Concrete(payload),
                        );
                        return Ok(LocalType::Concrete(payload));
                    }
                }
            }
        }
        if let ExprKind::Field {
            base: receiver,
            name,
            args: None,
        } = callee.kind
            && matches!(
                self.type_method_receiver(receiver),
                Ok(LocalType::Concrete(
                    PrimTy::I8
                        | PrimTy::I16
                        | PrimTy::I32
                        | PrimTy::I64
                        | PrimTy::U8
                        | PrimTy::U16
                        | PrimTy::U32
                        | PrimTy::U64
                        | PrimTy::ISize
                        | PrimTy::USize
                        | PrimTy::F32
                        | PrimTy::F64
                        | PrimTy::Byte
                        | PrimTy::Char
                ))
            )
        {
            return self.check_integer_method_call(expression, callee, receiver, name, args);
        }
        // A non-construction call never carries an update base.
        if base.is_some() {
            return Err(());
        }
        let signature = self
            .input
            .call_signatures
            .and_then(|signatures| signatures.get(&expression.hir_id))
            .filter(|signature| signature.callee == callee.hir_id)
            .cloned()
            .ok_or(())?;

        self.check_signature_call_args(expression, args, &signature)?;

        match signature.output {
            PrimitiveCallOutput::Primitive(output) => Ok(LocalType::Concrete(output)),
            PrimitiveCallOutput::Str => Ok(LocalType::Str),
            PrimitiveCallOutput::Record(def) => Ok(LocalType::Nominal(def)),
            PrimitiveCallOutput::Composite(shape) => {
                Ok(intern_composite_shape(&shape, &mut self.composite_types))
            }
            // Unit-output calls have no representable value type —
            // statement positions intercept them before this conversion,
            // so value positions stay gated with the unit-type slice.
            PrimitiveCallOutput::Unit => Err(()),
        }
    }

    /// Resolves the payload leaf type for a constructor-pattern
    /// argument: record-shaped variants key by the field name — the
    /// argument's own name for `field: pattern`, or the binding's name
    /// for a punned `field` — while tuple variants key positionally.
    fn pattern_payload_leaf(
        site: &EnumPatternSite,
        index: usize,
        arg: &sai_hir::patterns::PatArg<'hir>,
    ) -> Option<ConstructorFieldType> {
        if let Some(record) = &site.record {
            let sym = arg
                .name
                .map(|name| name.sym)
                .or_else(|| match arg.pat.kind {
                    PatKind::Binding {
                        name, sub: None, ..
                    } => Some(name.sym),
                    _ => None,
                });
            let sym = sym?;
            return record
                .iter()
                .find(|(field, _)| *field == sym)
                .map(|(_, leaf)| leaf.clone());
        }
        site.payload.get(index).cloned()
    }

    /// Checks the arguments of a record-shaped variant construction:
    /// each argument keys its field by name (or punning path) and the
    /// initializer checks leaf-wise against the field's type. Unknown
    /// or duplicate fields already diagnosed scan-side; they recover
    /// here by skipping the check.
    fn check_record_variant_args(
        &mut self,
        args: &'hir [sai_hir::expressions::Arg<'hir>],
        fields: &[(sai_hir::Symbol, ConstructorFieldType)],
    ) -> Result<(), ()> {
        for argument in args {
            let field_sym = if let Some(name) = argument.name {
                Some(name.sym)
            } else if let ExprKind::Path(path) = argument.expr.kind {
                if path.root == PathRoot::Plain
                    && path.segments.len() == 1
                    && path.segments[0].args.is_none()
                    && fields
                        .iter()
                        .any(|(sym, _)| *sym == path.segments[0].name.sym)
                {
                    Some(path.segments[0].name.sym)
                } else {
                    None
                }
            } else {
                None
            };
            let Some(field_sym) = field_sym else {
                continue;
            };
            let Some((_, expected)) = fields.iter().find(|(sym, _)| *sym == field_sym) else {
                continue;
            };
            self.check_constructor_leaf(argument.expr, expected)?;
        }
        Ok(())
    }

    /// The argument-checking half of a signed direct call: arity,
    /// named-argument errors, and per-argument parameter checks. Shared
    /// by value-position calls (whose output converts to a `LocalType`)
    /// and statement-position unit-output calls, which discard the
    /// result and need no representation.
    fn check_signature_call_args(
        &mut self,
        expression: &Expr<'hir>,
        args: &'hir [sai_hir::expressions::Arg<'hir>],
        signature: &PrimitiveCallSignature,
    ) -> Result<(), ()> {
        // A method call's receiver is not among the call's arguments,
        // so nothing else checks its interior — `N(v: true).get()`
        // would otherwise accept the constructor's mismatched fields
        // silently. Every signed call path funnels through here —
        // direct calls, nominal branch tails, and statement-position
        // unit calls — so the receiver validates once for all of them:
        // constructor and method-call receivers check their own
        // interiors through the shared entry point, and a projection
        // receiver's chain validates through its base.
        if let ExprKind::Call { callee, .. } = expression.kind {
            if let ExprKind::Field {
                base: receiver_base,
                args: None,
                ..
            } = callee.kind
            {
                self.check_method_receiver_interior(receiver_base)?;
            }
        }

        if args.len() != signature.parameters.len() {
            self.errors.push(PrimitiveBodyError {
                node: expression.hir_id,
                kind: PrimitiveBodyErrorKind::WrongArgumentCount {
                    expected: signature.parameters.len(),
                    found: args.len(),
                },
            });
        }

        // Check only the positional prefix shared by the source arguments and
        // the resolved signature. Unmatched extra arguments remain outside
        // this bounded checker slice, though named-argument errors are still
        // reported for every written argument.
        for (index, argument) in args.iter().enumerate() {
            if let Some(name) = argument.name {
                self.errors.push(PrimitiveBodyError {
                    node: expression.hir_id,
                    kind: PrimitiveBodyErrorKind::NamedArgumentOnFunction {
                        name_span: name.span,
                    },
                });
            }
            let Some(expected) = signature.parameters.get(index).cloned() else {
                continue;
            };
            // Tainted argument trees (`bump(self.missing + 1)`) recover like
            // the statement-position tainted path: the argument type is
            // `Error`, the parameter unify no-ops, and the field error is
            // kept instead of gating the method.
            if self.expression_has_unknown_field_error(argument.expr) {
                self.check_error_tainted_expression(argument.expr)?;
                // Preserve the error literal variable so the parameter
                // expectation still constrains the tainted literal —
                // `let n = 300 + self.missing; take_u8(n)` must keep the
                // out-of-range diagnostic (mirrors `check_expr_value`).
                let local_type =
                    if let Some(id) = self.error_tainted_literal_variable(argument.expr) {
                        LocalType::ErrorLiteralVariable(id)
                    } else {
                        LocalType::Error(self.known_error_tainted_result_type(argument.expr))
                    };
                self.record_expression_type(argument.expr.hir_id, local_type);
                self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                continue;
            }
            match argument.expr.kind {
                ExprKind::Lit(literal) => {
                    // A `Str` literal only fits a `Str` parameter; against a
                    // primitive parameter a non-primitive literal gates like
                    // before (no kind to check it against).
                    if matches!(expected, PrimitiveCallParameter::Primitive(_))
                        && primitive_literal_kind(literal).is_none()
                    {
                        return Err(());
                    }
                    self.check_call_parameter_literal(expected, literal, argument.expr.hir_id)?;
                }
                ExprKind::Path(_) => {
                    // A keyed bare `None` argument types as its enum's
                    // nominal identity exactly like the qualified field
                    // spelling in the arm below — the scan enters both
                    // into the same table by their own hir id.
                    let local_type = if let Some(def) = self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&argument.expr.hir_id))
                        .copied()
                    {
                        LocalType::Nominal(def)
                    } else {
                        self.check_local_path(argument.expr)?
                    };
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                // A known self field passes its declared type like a path
                // argument — a `Str` field reads as `Str`; an unknown
                // field recovers through the tainted leaf path so the
                // `UnknownField` diagnostic survives.
                ExprKind::Field { .. } => {
                    let local_type = if let Some(field_type) = self
                        .input
                        .self_field_projections
                        .and_then(|fields| fields.get(&argument.expr.hir_id))
                        .copied()
                    {
                        LocalType::Concrete(field_type)
                    } else if let Some(def) = self
                        .input
                        .enum_unit_variant_sites
                        .and_then(|sites| sites.get(&argument.expr.hir_id))
                    {
                        // `take(Color.Red)` — a unit variant argument
                        // types as its enum's nominal identity.
                        LocalType::Nominal(*def)
                    } else if let Some(def) = self
                        .input
                        .nominal_field_projections
                        .and_then(|fields| fields.get(&argument.expr.hir_id))
                    {
                        // `take(rule.role)` — an enum/record-typed field
                        // projection passes its nominal identity like the
                        // unit variant above.
                        LocalType::Nominal(*def)
                    } else if self
                        .input
                        .str_self_field_projections
                        .and_then(|fields| fields.get(&argument.expr.hir_id))
                        .is_some()
                    {
                        LocalType::Str
                    } else if self.expression_has_unknown_field_error(argument.expr) {
                        self.check_error_tainted_expression(argument.expr)?;
                        LocalType::Error(self.known_error_tainted_result_type(argument.expr))
                    } else {
                        return Err(());
                    };
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                // `takes(xs[0])` — an indexed argument types through the
                // same builtin indexing walk every other position uses:
                // the interned composite carries the element type for
                // primitive and nominal elements alike.
                ExprKind::Index(base, index) => {
                    let local_type = self.check_builtin_index(base, index)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                // `takes(pair.0)` — a tuple-projection argument types
                // through the same projection walk the tail positions
                // use: the interned composite carries the element type,
                // and the parameter check reports the exact mismatch a
                // wrong element produces.
                ExprKind::TupleField { base, index } => {
                    let local_type =
                        self.check_tuple_field_projection(base, index, argument.expr.hir_id)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Call { .. } => {
                    let local_type = self.check_direct_call(argument.expr)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Binary(BinOp::Rem, left, right)
                    if is_supported_direct_call_remainder_operands(
                        left,
                        right,
                        self.input.self_field_projections,
                    ) =>
                {
                    let local_type = self.check_remainder(left, right, argument.expr.hir_id)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Binary(
                    operator @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div),
                    left,
                    right,
                ) if is_supported_direct_call_arithmetic_operands(
                    left,
                    right,
                    self.input.self_field_projections,
                    self.input.call_signatures,
                ) =>
                {
                    let local_type = self.check_direct_call_arithmetic(
                        operator,
                        left,
                        right,
                        argument.expr.hir_id,
                    )?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Binary(
                    operator @ (BinOp::Eq
                    | BinOp::Ne
                    | BinOp::Lt
                    | BinOp::Le
                    | BinOp::Gt
                    | BinOp::Ge),
                    left,
                    right,
                ) if is_supported_direct_call_comparison_operands(
                    left,
                    right,
                    self.input.self_field_projections,
                ) =>
                {
                    let local_type = self.check_comparison(operator, left, right)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Binary(operator @ (BinOp::And | BinOp::Or), left, right)
                    if is_supported_direct_call_logical_operands(
                        left,
                        right,
                        self.input.self_field_projections,
                    ) =>
                {
                    let local_type = self.check_direct_call_logical(operator, left, right)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Binary(operator @ (BinOp::Shl | BinOp::Shr), left, right)
                    if is_supported_direct_call_shift_operands(
                        left,
                        right,
                        self.input.self_field_projections,
                    ) =>
                {
                    let local_type =
                        self.check_shift(operator, left, right, argument.expr.hir_id, true)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Binary(
                    operator @ (BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor),
                    left,
                    right,
                ) if is_supported_direct_call_bitwise_operands(
                    left,
                    right,
                    self.input.self_field_projections,
                ) =>
                {
                    let local_type =
                        self.check_bitwise(operator, left, right, argument.expr.hir_id)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Unary(UnOp::Not, operand)
                    if is_supported_direct_call_not_operand(
                        operand,
                        self.input.self_field_projections,
                    ) =>
                {
                    let local_type = self.check_direct_call_logical_not(operand)?;
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Unary(UnOp::BitNot, operand)
                    if is_supported_direct_call_bitwise_not_operand(
                        operand,
                        self.input.self_field_projections,
                    ) =>
                {
                    let local_type = match operand.kind {
                        ExprKind::Lit(Lit::Int { .. } | Lit::Byte(_)) => {
                            let expected = match expected {
                                PrimitiveCallParameter::Primitive(expected) => expected,
                                // `~lit` under a `Str` parameter checks the
                                // literal against its own family first, then
                                // the `Str` expectation reports the mismatch.
                                PrimitiveCallParameter::Str => match operand.kind {
                                    ExprKind::Lit(Lit::Int { .. }) => PrimTy::I64,
                                    ExprKind::Lit(Lit::Byte(_)) => PrimTy::Byte,
                                    _ => return Err(()),
                                },
                                PrimitiveCallParameter::Record(_)
                                | PrimitiveCallParameter::Composite(_) => return Err(()),
                            };
                            self.check_direct_call_bitwise_not_literal(operand, expected)?
                        }
                        // A field operand desugars to `let t = self.f`, so
                        // the operator check runs on the declared type
                        // without the path deferral guards.
                        ExprKind::Field { .. } => self.check_direct_call_unary_field(
                            operand,
                            UnOp::BitNot,
                            argument.expr.hir_id,
                        )?,
                        _ => self.check_bitwise_not_path(operand, argument.expr.hir_id)?,
                    };
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                ExprKind::Unary(UnOp::Neg, operand)
                    if is_supported_direct_call_neg_operand(
                        operand,
                        self.input.self_field_projections,
                    ) =>
                {
                    let local_type = if matches!(operand.kind, ExprKind::Field { .. }) {
                        self.check_direct_call_unary_field(
                            operand,
                            UnOp::Neg,
                            argument.expr.hir_id,
                        )?
                    } else {
                        self.check_direct_call_neg_path(operand, argument.expr.hir_id)?
                    };
                    self.record_expression_type(argument.expr.hir_id, local_type);
                    self.check_call_parameter(local_type, expected, argument.expr.hir_id)?;
                }
                // `if`/`match` arguments check against the parameter type
                // through the same branch join the tail position uses —
                // `bump(if c { 1 } else { 2 })` behaves as `bump(1)` when
                // the parameter is `I32`.
                ExprKind::If { .. } | ExprKind::Match { .. } | ExprKind::Loop { .. } => {
                    match expected {
                        PrimitiveCallParameter::Primitive(expected) => {
                            self.check_expr_expected(argument.expr, expected)?;
                            self.record_expression_type(
                                argument.expr.hir_id,
                                LocalType::Concrete(expected),
                            );
                        }
                        // `take_str(if c { "a" } else { "b" })` — the `Str`
                        // initializer walk checks condition, branches, and
                        // arms like `let _: Str = if ..`.
                        PrimitiveCallParameter::Str => {
                            self.check_str_annotated_initializer(argument.expr)?;
                        }
                        PrimitiveCallParameter::Record(_)
                        | PrimitiveCallParameter::Composite(_) => return Err(()),
                    }
                }
                // A `{ ...; e }` argument checks its inner statements and
                // tail against the parameter type like any other value
                // block — `bump({ 1 })` behaves as `bump(1)`; under a `Str`
                // parameter the `Str` initializer walk handles it the same
                // way `let s: Str = { "a" }` does.
                ExprKind::Block(block) => {
                    if block.safety != Safety::Safe {
                        return Err(());
                    }
                    match expected {
                        PrimitiveCallParameter::Primitive(expected) => {
                            self.check_block_expected(block, expected)?;
                            self.record_expression_type(
                                argument.expr.hir_id,
                                LocalType::Concrete(expected),
                            );
                        }
                        PrimitiveCallParameter::Str => {
                            self.check_str_annotated_initializer(argument.expr)?;
                        }
                        PrimitiveCallParameter::Record(_)
                        | PrimitiveCallParameter::Composite(_) => return Err(()),
                    }
                }
                // A composite literal argument — `first((1, true))` /
                // `sum([1, 2, 3])` — checks leaf-wise against the
                // parameter's shape exactly like a composite annotated
                // initializer does (spec 6.5.1).
                ExprKind::Tuple(_) | ExprKind::Array(_) => {
                    let PrimitiveCallParameter::Composite(shape) = &expected else {
                        return Err(());
                    };
                    let interned = intern_composite_shape(shape, &mut self.composite_types);
                    self.check_composite_expr_expected(argument.expr, interned)?;
                }
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn check_bitwise_not_path(
        &mut self,
        operand: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        // `-xs[0]`/`~t.0` — a projection operand reads its concrete
        // element type through the shared operand probe exactly like
        // the field fast path reads the declared field type: a
        // container element carries no literal variable and no binding
        // cycle, so the deferral machinery below does not apply.
        if matches!(
            operand.kind,
            ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) {
            let local_type = self.check_operand_local_type(operand)?;
            let operand_type = self
                .concrete_local_type(local_type)
                .filter(|primitive| supports_primitive_literal(*primitive))
                .ok_or(())?;
            if !is_bitwise_primitive(operand_type) {
                self.errors.push(PrimitiveBodyError {
                    node: expression,
                    kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                        operator: UnOp::BitNot,
                        operand: operand_type,
                    },
                });
            }
            return Ok(LocalType::Concrete(operand_type));
        }
        let source_type = self.check_local_path(operand)?;
        if self.const_path_local_type(operand).is_none() {
            let source_binding = self.plain_local_path_binding(operand).ok_or(())?;
            if self
                .deferred_bitnot_result_bindings
                .contains(&source_binding)
            {
                return Err(());
            }
        }
        if let LocalType::LiteralVariable(id) = source_type {
            let is_eligible_literal_source = self.is_eligible_unannotated_literal_path(operand);
            if is_eligible_literal_source
                && self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer && variable.resolved.is_none()
                })
            {
                // A direct integer literal local or its simple unannotated
                // alias can share its inference variable with this BitNot
                // result. The enclosing call's parameter expectation resolves
                // both facts and performs the range check at the source
                // literal.
                return Ok(source_type);
            }
        }

        let operand_type = self
            .concrete_local_type(source_type)
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;
        if !is_bitwise_primitive(operand_type) {
            self.errors.push(PrimitiveBodyError {
                node: expression,
                kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                    operator: UnOp::BitNot,
                    operand: operand_type,
                },
            });
        }
        Ok(LocalType::Concrete(operand_type))
    }

    fn check_direct_call_bitwise_not_literal(
        &mut self,
        operand: &'hir Expr<'hir>,
        expected: PrimTy,
    ) -> Result<LocalType, ()> {
        let ExprKind::Lit(literal) = operand.kind else {
            return Err(());
        };
        match primitive_literal_kind(literal) {
            Some(PrimitiveLiteralKind::Integer) => {
                self.check_annotated_literal(
                    expected,
                    literal,
                    PrimitiveLiteralKind::Integer,
                    operand.hir_id,
                );
                Ok(LocalType::Concrete(expected))
            }
            Some(PrimitiveLiteralKind::Byte) => {
                self.record_expression_type(operand.hir_id, LocalType::Concrete(PrimTy::Byte));
                Ok(LocalType::Concrete(PrimTy::Byte))
            }
            _ => Err(()),
        }
    }

    fn check_direct_call_neg_path(
        &mut self,
        operand: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        // `-xs[0]`/`~t.0` — a projection operand reads its concrete
        // element type through the shared operand probe exactly like
        // the field fast path reads the declared field type: a
        // container element carries no literal variable and no binding
        // cycle, so the deferral machinery below does not apply.
        if matches!(
            operand.kind,
            ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) {
            let local_type = self.check_operand_local_type(operand)?;
            let operand_type = self
                .concrete_local_type(local_type)
                .filter(|primitive| supports_primitive_literal(*primitive))
                .ok_or(())?;
            if !is_neg_primitive(operand_type) {
                self.errors.push(PrimitiveBodyError {
                    node: expression,
                    kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                        operator: UnOp::Neg,
                        operand: operand_type,
                    },
                });
            }
            return Ok(LocalType::Concrete(operand_type));
        }
        let source_type = self.check_local_path(operand)?;
        if self.const_path_local_type(operand).is_none() {
            let source_binding = self.plain_local_path_binding(operand).ok_or(())?;
            if self.deferred_neg_result_bindings.contains(&source_binding) {
                return Err(());
            }
        }
        if let LocalType::LiteralVariable(id) = source_type {
            let is_eligible_literal_source = self.is_eligible_unannotated_literal_path(operand);
            if is_eligible_literal_source
                && self.literal_variables.get(id).is_some_and(|variable| {
                    matches!(
                        variable.kind,
                        PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                    ) && variable.resolved.is_none()
                })
            {
                // A direct numeric literal local or its simple unannotated
                // alias can share its inference variable with this Neg
                // result. The enclosing call's parameter expectation
                // resolves it, and the deferred `Neg` trait check rejects an
                // unsigned integer resolution at the unary expression.
                let diagnostic_index = self.errors.len() + self.pending_operator_trait_count;
                self.pending_operator_trait_count += 1;
                self.literal_variables
                    .get_mut(id)
                    .ok_or(())?
                    .pending_neg_traits
                    .push(PendingNegTraitSite {
                        expression,
                        diagnostic_index,
                    });
                return Ok(source_type);
            }
        }

        let operand_type = self
            .concrete_local_type(source_type)
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;
        if !is_neg_primitive(operand_type) {
            self.errors.push(PrimitiveBodyError {
                node: expression,
                kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                    operator: UnOp::Neg,
                    operand: operand_type,
                },
            });
        }
        Ok(LocalType::Concrete(operand_type))
    }

    fn check_local_initializer_neg_path(
        &mut self,
        operand: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<(LocalType, bool), ()> {
        // `-xs[0]`/`~t.0` — a projection operand reads its concrete
        // element type through the shared operand probe exactly like
        // the field fast path reads the declared field type: a
        // container element carries no literal variable and no binding
        // cycle, so the deferral machinery below does not apply.
        if matches!(
            operand.kind,
            ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) {
            let local_type = self.check_operand_local_type(operand)?;
            let operand_type = self
                .concrete_local_type(local_type)
                .filter(|primitive| supports_primitive_literal(*primitive))
                .ok_or(())?;
            if !is_neg_primitive(operand_type) {
                self.errors.push(PrimitiveBodyError {
                    node: expression,
                    kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                        operator: UnOp::Neg,
                        operand: operand_type,
                    },
                });
            }
            return Ok((LocalType::Concrete(operand_type), false));
        }
        // `-self.f` reads the field's declared type — a concrete type, so
        // the literal-variable deferral and binding cycle guard below do
        // not apply.
        if let ExprKind::Field { .. } = operand.kind {
            let operand_type = self
                .input
                .self_field_projections
                .and_then(|fields| fields.get(&operand.hir_id))
                .copied()
                .ok_or(())?;
            self.record_expression_type(operand.hir_id, LocalType::Concrete(operand_type));
            if !is_neg_primitive(operand_type) {
                self.errors.push(PrimitiveBodyError {
                    node: expression,
                    kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                        operator: UnOp::Neg,
                        operand: operand_type,
                    },
                });
            }
            return Ok((LocalType::Concrete(operand_type), false));
        }
        let source_type = self.check_local_path(operand)?;
        if self.const_path_local_type(operand).is_none() {
            let source_binding = self.plain_local_path_binding(operand).ok_or(())?;
            if self.deferred_neg_result_bindings.contains(&source_binding) {
                return Err(());
            }
        }
        if let LocalType::LiteralVariable(id) = source_type {
            let eligible_literal_path = self.is_eligible_unannotated_literal_path(operand);
            if eligible_literal_path
                && self.literal_variables.get(id).is_some_and(|variable| {
                    matches!(
                        variable.kind,
                        PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
                    ) && variable.resolved.is_none()
                })
            {
                let diagnostic_index = self.errors.len() + self.pending_operator_trait_count;
                self.pending_operator_trait_count += 1;
                self.literal_variables
                    .get_mut(id)
                    .ok_or(())?
                    .pending_neg_traits
                    .push(PendingNegTraitSite {
                        expression,
                        diagnostic_index,
                    });
                return Ok((source_type, true));
            }
        }

        let operand_type = self
            .concrete_local_type(source_type)
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;
        if !is_neg_primitive(operand_type) {
            self.errors.push(PrimitiveBodyError {
                node: expression,
                kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                    operator: UnOp::Neg,
                    operand: operand_type,
                },
            });
        }
        Ok((LocalType::Concrete(operand_type), false))
    }

    fn check_local_initializer_bitwise_not_path(
        &mut self,
        operand: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<(LocalType, bool), ()> {
        // `-xs[0]`/`~t.0` — a projection operand reads its concrete
        // element type through the shared operand probe exactly like
        // the field fast path reads the declared field type: a
        // container element carries no literal variable and no binding
        // cycle, so the deferral machinery below does not apply.
        if matches!(
            operand.kind,
            ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) {
            let local_type = self.check_operand_local_type(operand)?;
            let operand_type = self
                .concrete_local_type(local_type)
                .filter(|primitive| supports_primitive_literal(*primitive))
                .ok_or(())?;
            if !is_bitwise_primitive(operand_type) {
                self.errors.push(PrimitiveBodyError {
                    node: expression,
                    kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                        operator: UnOp::BitNot,
                        operand: operand_type,
                    },
                });
            }
            return Ok((LocalType::Concrete(operand_type), false));
        }
        // `~self.f` reads the field's declared type — see the `Neg` arm.
        if let ExprKind::Field { .. } = operand.kind {
            let operand_type = self
                .input
                .self_field_projections
                .and_then(|fields| fields.get(&operand.hir_id))
                .copied()
                .ok_or(())?;
            self.record_expression_type(operand.hir_id, LocalType::Concrete(operand_type));
            if !is_bitwise_primitive(operand_type) {
                self.errors.push(PrimitiveBodyError {
                    node: expression,
                    kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                        operator: UnOp::BitNot,
                        operand: operand_type,
                    },
                });
            }
            return Ok((LocalType::Concrete(operand_type), false));
        }
        let source_type = self.check_local_path(operand)?;
        if self.const_path_local_type(operand).is_none() {
            let source_binding = self.plain_local_path_binding(operand).ok_or(())?;
            if self
                .deferred_bitnot_result_bindings
                .contains(&source_binding)
            {
                return Err(());
            }
        }
        if let LocalType::LiteralVariable(id) = source_type {
            let eligible_literal_path = self.is_eligible_unannotated_literal_path(operand);
            if eligible_literal_path
                && self.literal_variables.get(id).is_some_and(|variable| {
                    variable.kind == PrimitiveLiteralKind::Integer && variable.resolved.is_none()
                })
            {
                // An unresolved integer literal can resolve only to one of
                // the integer primitives, and every such primitive
                // implements BitNot. Share its variable with the result
                // without reserving a deferred diagnostic slot.
                return Ok((source_type, true));
            }
        }

        let operand_type = self
            .concrete_local_type(source_type)
            .filter(|primitive| supports_primitive_literal(*primitive))
            .ok_or(())?;
        if !is_bitwise_primitive(operand_type) {
            self.errors.push(PrimitiveBodyError {
                node: expression,
                kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                    operator: UnOp::BitNot,
                    operand: operand_type,
                },
            });
        }
        Ok((LocalType::Concrete(operand_type), false))
    }

    // A `self.f` operand inside `-`/`~` call arguments evaluates through
    // the operand path and applies the operator's primitive check to the
    // declared field type.
    fn check_direct_call_unary_field(
        &mut self,
        operand: &'hir Expr<'hir>,
        operator: UnOp,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        let operand_type = self
            .check_operand_local_type(operand)
            .ok()
            .and_then(|local_type| self.concrete_local_type(local_type))
            .ok_or(())?;
        let supported = match operator {
            UnOp::Neg => is_neg_primitive(operand_type),
            _ => is_bitwise_primitive(operand_type),
        };
        if !supported {
            self.errors.push(PrimitiveBodyError {
                node: expression,
                kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                    operator,
                    operand: operand_type,
                },
            });
        }
        Ok(LocalType::Concrete(operand_type))
    }

    fn check_logical_not(&mut self, operand: &'hir Expr<'hir>) -> Result<LocalType, ()> {
        // The shared probe falls back to the literal-variable family
        // default, so `apply_bool(not inferred)` reports the `Bool`
        // mismatch like the initializer positions.
        let operand_type = self.check_logical_operand_probe(operand)?;
        match primitive_bool_operand_result(operand_type) {
            PrimitiveBoolOperandResult::Bool => {}
            PrimitiveBoolOperandResult::TypeMismatch { found } => {
                self.errors.push(PrimitiveBodyError {
                    node: operand.hir_id,
                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                        expected: PrimTy::Bool,
                        found,
                    },
                });
            }
            PrimitiveBoolOperandResult::Unsupported => return Err(()),
        }
        Ok(LocalType::Concrete(PrimTy::Bool))
    }

    fn check_direct_call_logical_not(
        &mut self,
        operand: &'hir Expr<'hir>,
    ) -> Result<LocalType, ()> {
        match operand.kind {
            ExprKind::Lit(Lit::Bool(_)) => {
                let bool_type = LocalType::Concrete(PrimTy::Bool);
                self.record_expression_type(operand.hir_id, bool_type);
                Ok(bool_type)
            }
            ExprKind::Path(_) => self.check_logical_not(operand),
            ExprKind::Field { .. } => {
                let operand_type = self
                    .check_operand_local_type(operand)
                    .ok()
                    .and_then(|local_type| self.concrete_local_type(local_type))
                    .ok_or(())?;
                match primitive_bool_operand_result(operand_type) {
                    PrimitiveBoolOperandResult::Bool => {}
                    PrimitiveBoolOperandResult::TypeMismatch { found } => {
                        self.errors.push(PrimitiveBodyError {
                            node: operand.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                expected: PrimTy::Bool,
                                found,
                            },
                        });
                    }
                    PrimitiveBoolOperandResult::Unsupported => return Err(()),
                }
                Ok(LocalType::Concrete(PrimTy::Bool))
            }
            _ => Err(()),
        }
    }

    fn check_direct_call_arithmetic(
        &mut self,
        operator: BinOp,
        left: &'hir Expr<'hir>,
        right: &'hir Expr<'hir>,
        expression: HirId,
    ) -> Result<LocalType, ()> {
        if matches!(
            (left.kind, right.kind),
            (
                ExprKind::Lit(Lit::Float { .. }),
                ExprKind::Lit(Lit::Float { .. })
            )
        ) {
            if !matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
                return Err(());
            }
            let ExprKind::Lit(left_literal) = left.kind else {
                return Err(());
            };
            let ExprKind::Lit(right_literal) = right.kind else {
                return Err(());
            };
            let local_type = self.local_type_for_unannotated_literal(
                left_literal,
                PrimitiveLiteralKind::FloatingPoint,
                left.hir_id,
            );
            let LocalType::LiteralVariable(id) = local_type else {
                return Err(());
            };
            self.add_float_literal_constraint(id, right_literal, right.hir_id)?;
            return Ok(local_type);
        }

        self.check_arithmetic(operator, left, right, expression)
    }

    fn expression_has_unknown_field_error(&self, expression: &Expr<'hir>) -> bool {
        if self
            .input
            .unknown_self_fields
            .is_some_and(|fields| fields.contains(&expression.hir_id))
        {
            return true;
        }
        match expression.kind {
            ExprKind::Path(_) => self.resolve_local_path(expression).is_ok_and(|local_type| {
                matches!(
                    local_type,
                    LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
                )
            }),
            ExprKind::Unary(_, operand) => self.expression_has_unknown_field_error(operand),
            ExprKind::Binary(_, left, right) => {
                self.expression_has_unknown_field_error(left)
                    || self.expression_has_unknown_field_error(right)
            }
            _ => false,
        }
    }

    fn error_tainted_literal_variable(&mut self, expression: &Expr<'hir>) -> Option<usize> {
        if let ExprKind::Path(_) = expression.kind {
            let binding = self.plain_local_path_binding(expression)?;
            return match self.known_bindings.get(&binding).copied()? {
                LocalType::ErrorLiteralVariable(id) => Some(id),
                _ => None,
            };
        }

        let ExprKind::Binary(operator, left, right) = expression.kind else {
            return None;
        };
        if !self.expression_has_unknown_field_error(right) {
            return None;
        }
        if matches!(operator, BinOp::Shl | BinOp::Shr) {
            // `lit << self.missing` — the clean left subtree was already
            // evaluated as an operand by the recovery walker; reuse its
            // literal variable so the expected type still constrains the
            // literals (a `256` left of a `U8` shift reports
            // `LiteralOutOfRange` instead of defaulting to `I64`).
            return match self.check_operand_local_type(left) {
                Ok(LocalType::LiteralVariable(id)) => Some(id),
                _ => None,
            };
        }
        if !matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
            return None;
        }
        let ExprKind::Lit(literal) = left.kind else {
            // A nested literal-only subtree (`(256 + 1) + self.missing`)
            // keeps its literal variable the same way.
            return match self.check_operand_local_type(left) {
                Ok(LocalType::LiteralVariable(id)) => Some(id),
                _ => None,
            };
        };
        let kind = primitive_literal_kind(literal)?;
        if !matches!(
            kind,
            PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
        ) {
            return None;
        }
        let right_is_unresolved_error_literal = self
            .plain_local_path_binding(right)
            .and_then(|binding| self.known_bindings.get(&binding).copied())
            .is_some_and(|local_type| match local_type {
                LocalType::ErrorLiteralVariable(id) => self
                    .literal_variables
                    .get(id)
                    .is_some_and(|variable| variable.resolved.is_none()),
                _ => false,
            });
        if right_is_unresolved_error_literal {
            return None;
        }
        if let Some(right_type) = self.known_recovery_operand_type(right) {
            if !matches!(
                primitive_arithmetic_literal_left_result(operator, kind, right_type),
                PrimitiveArithmeticResult::TypeMismatch { .. }
            ) {
                return None;
            }
        }
        match self.local_type_for_unannotated_literal(literal, kind, left.hir_id) {
            LocalType::LiteralVariable(id) => Some(id),
            LocalType::Concrete(_)
            | LocalType::Str
            | LocalType::Error(_)
            | LocalType::ErrorLiteralVariable(_)
            | LocalType::Composite(_)
            | LocalType::Nominal(_) => None,
        }
    }

    fn known_error_tainted_result_type(&self, expression: &Expr<'hir>) -> Option<PrimTy> {
        match expression.kind {
            ExprKind::Path(_) => self.known_recovery_operand_type(expression),
            ExprKind::Unary(UnOp::Not, _) => Some(PrimTy::Bool),
            // `Neg`/`BitNot` both return their operand's type, so a
            // recoverable operand type is the tainted result type.
            ExprKind::Unary(UnOp::Neg | UnOp::BitNot, operand) => {
                self.known_recovery_operand_type(operand)
            }
            ExprKind::Binary(
                BinOp::And
                | BinOp::Or
                | BinOp::Eq
                | BinOp::Ne
                | BinOp::Lt
                | BinOp::Le
                | BinOp::Gt
                | BinOp::Ge,
                _,
                _,
            ) => Some(PrimTy::Bool),
            ExprKind::Binary(
                operator @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div),
                left,
                right,
            ) => {
                if self.expression_has_unknown_field_error(left) {
                    self.known_recovery_operand_type(left)
                } else if let Some(left_type) = self.known_recovery_operand_type(left) {
                    Some(left_type)
                } else if let (ExprKind::Lit(literal), Some(right_type)) =
                    (left.kind, self.known_recovery_operand_type(right))
                {
                    let literal_kind = primitive_literal_kind(literal)?;
                    match primitive_arithmetic_literal_left_result(
                        operator,
                        literal_kind,
                        right_type,
                    ) {
                        PrimitiveArithmeticResult::Type(result) => Some(result),
                        PrimitiveArithmeticResult::TypeMismatch { .. }
                        | PrimitiveArithmeticResult::Unsupported => None,
                    }
                } else {
                    None
                }
            }
            ExprKind::Binary(
                BinOp::Rem
                | BinOp::WrapAdd
                | BinOp::WrapSub
                | BinOp::WrapMul
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Shl
                | BinOp::Shr,
                left,
                _,
            ) if !self.expression_has_unknown_field_error(left) => {
                self.known_recovery_operand_type(left)
            }
            _ => None,
        }
    }

    fn check_error_tainted_expression(&mut self, expression: &Expr<'hir>) -> Result<(), ()> {
        let ExprKind::Binary(operator, left, right) = expression.kind else {
            return match expression.kind {
                ExprKind::Field { .. }
                    if self
                        .input
                        .unknown_self_fields
                        .is_some_and(|fields| fields.contains(&expression.hir_id)) =>
                {
                    Ok(())
                }
                ExprKind::Path(_)
                    if self.check_local_path(expression).is_ok_and(|local_type| {
                        matches!(
                            local_type,
                            LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
                        )
                    }) =>
                {
                    Ok(())
                }
                ExprKind::Unary(UnOp::Not, operand)
                    if matches!(operand.kind, ExprKind::Path(_))
                        && self.check_local_path(operand).is_ok_and(|local_type| {
                            matches!(
                                local_type,
                                LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
                            )
                        }) =>
                {
                    if self.has_unresolved_error_literal_path(operand) {
                        return Err(());
                    }
                    if let Some(operand_type) = self.known_recovery_operand_type(operand) {
                        match primitive_bool_operand_result(operand_type) {
                            PrimitiveBoolOperandResult::Bool => {}
                            PrimitiveBoolOperandResult::TypeMismatch { found } => {
                                self.errors.push(PrimitiveBodyError {
                                    node: operand.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                                        expected: PrimTy::Bool,
                                        found,
                                    },
                                });
                            }
                            PrimitiveBoolOperandResult::Unsupported => return Err(()),
                        }
                    }
                    Ok(())
                }
                ExprKind::Unary(operator, operand)
                    if matches!(operator, UnOp::Neg | UnOp::BitNot)
                        && (match operand.kind {
                            ExprKind::Path(_) => {
                                self.check_local_path(operand).is_ok_and(|local_type| {
                                    matches!(
                                        local_type,
                                        LocalType::Error(_) | LocalType::ErrorLiteralVariable(_)
                                    )
                                })
                            }
                            // `~self.missing` recovers like the path form:
                            // the driver reports the unknown field; the
                            // operand type is unrecoverable here, so no
                            // operator check runs.
                            ExprKind::Field { .. } => self
                                .input
                                .unknown_self_fields
                                .is_some_and(|fields| fields.contains(&operand.hir_id)),
                            _ => false,
                        }) =>
                {
                    if self.has_unresolved_error_literal_path(operand) {
                        return Err(());
                    }
                    if let Some(operand_type) = self.known_recovery_operand_type(operand) {
                        let supported = match operator {
                            UnOp::Neg => is_neg_primitive(operand_type),
                            _ => is_bitwise_primitive(operand_type),
                        };
                        if !supported {
                            self.errors.push(PrimitiveBodyError {
                                node: expression.hir_id,
                                kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                                    operator,
                                    operand: operand_type,
                                },
                            });
                        }
                    }
                    Ok(())
                }
                ExprKind::Unary(UnOp::Not, operand)
                    if self.expression_has_unknown_field_error(operand)
                        && self.is_supported_error_tainted_operand(operand) =>
                {
                    Ok(())
                }
                _ => Err(()),
            };
        };
        let left_has_error = self.expression_has_unknown_field_error(left);
        let right_has_error = self.expression_has_unknown_field_error(right);
        if self.has_unresolved_error_literal_path(left)
            || self.has_unresolved_error_literal_path(right)
        {
            return Err(());
        }
        // Evaluate clean non-leaf operands through the desugared `let t =
        // e` path so the shape and diagnostic phases can type them — the
        // result lands in `expression_type_candidates`, which
        // `known_recovery_operand_type` consults. A clean operand the
        // primary checker cannot type gates the whole expression just as
        // it would untainted. Evaluated operands are remembered so the
        // diagnostic walkers below skip them: their leaf errors were
        // already emitted by the real checkers.
        let mut evaluated_clean_operands = HashSet::new();
        for operand in [left, right] {
            if !self.expression_has_unknown_field_error(operand)
                && !matches!(
                    operand.kind,
                    ExprKind::Lit(_) | ExprKind::Path(_) | ExprKind::Field { .. }
                )
                && self.is_supported_error_tainted_operand(operand)
            {
                if self.check_operand_local_type(operand).is_err() {
                    return Err(());
                }
                evaluated_clean_operands.insert(operand.hir_id);
            }
        }
        if !self.is_supported_error_tainted_binary_shape(
            operator,
            left,
            right,
            left_has_error,
            right_has_error,
        ) {
            return Err(());
        }
        if !left_has_error && !right_has_error {
            return Err(());
        }

        match operator {
            BinOp::And | BinOp::Or => {
                for operand in [left, right] {
                    // A clean operand already evaluated through
                    // `check_operand_local_type` produced its own
                    // diagnostics — walking it again would duplicate
                    // each leaf error. The operand-position `Bool`
                    // requirement is not part of that evaluation, so it
                    // is enforced here from the recorded result type.
                    if evaluated_clean_operands.contains(&operand.hir_id) {
                        if let Some(operand_type) = self.known_recovery_operand_type(operand) {
                            match primitive_bool_operand_result(operand_type) {
                                PrimitiveBoolOperandResult::Bool => {}
                                PrimitiveBoolOperandResult::TypeMismatch { found } => {
                                    self.errors.push(PrimitiveBodyError {
                                        node: operand.hir_id,
                                        kind: PrimitiveBodyErrorKind::TypeMismatch {
                                            expected: PrimTy::Bool,
                                            found,
                                        },
                                    });
                                }
                                PrimitiveBoolOperandResult::Unsupported => return Err(()),
                            }
                        }
                        continue;
                    }
                    self.check_error_tainted_logical_operand(operand)?;
                }
            }
            BinOp::Shl | BinOp::Shr => {
                if let Some(left_type) = self.known_recovery_operand_type(left) {
                    if !is_bitwise_primitive(left_type) {
                        self.report_operator_not_supported(
                            expression.hir_id,
                            operator,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    }
                }
                if !right_has_error {
                    if let ExprKind::Lit(literal) = right.kind {
                        if primitive_literal_kind(literal) != Some(PrimitiveLiteralKind::Integer) {
                            return Err(());
                        }
                        self.check_annotated_literal(
                            PrimTy::U32,
                            literal,
                            PrimitiveLiteralKind::Integer,
                            right.hir_id,
                        );
                    } else if let Some(id) = self.unresolved_integer_literal_variable(right) {
                        // An evaluated literal-variable count — `1 + 2`
                        // — resolves to `U32` exactly like the primary
                        // shift checker's count position.
                        self.resolve_literal_variable(id, PrimTy::U32)?;
                    }
                }
                if let Some(right_type) = self.known_recovery_operand_type(right) {
                    if right_type != PrimTy::U32 {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                expected: PrimTy::U32,
                                found: right_type,
                            },
                        });
                    }
                }
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                match (
                    self.known_recovery_operand_type(left),
                    self.known_recovery_operand_type(right),
                ) {
                    (Some(left_type), Some(right_type)) => {
                        match primitive_arithmetic_result(operator, left_type, right_type) {
                            PrimitiveArithmeticResult::Type(_) => {}
                            PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                                self.errors.push(PrimitiveBodyError {
                                    node: right.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                                });
                            }
                            PrimitiveArithmeticResult::Unsupported => return Err(()),
                        }
                    }
                    (Some(left_type), None) if left_has_error => {
                        if !is_arithmetic_primitive(left_type) {
                            return Err(());
                        }
                        let ExprKind::Lit(literal) = right.kind else {
                            return Ok(());
                        };
                        let Some(
                            literal_kind @ (PrimitiveLiteralKind::Integer
                            | PrimitiveLiteralKind::FloatingPoint),
                        ) = primitive_literal_kind(literal)
                        else {
                            return Err(());
                        };
                        if primitive_arithmetic_literal_expected_type(
                            operator,
                            left_type,
                            literal_kind,
                        )
                        .is_none()
                        {
                            return Err(());
                        }
                        self.check_annotated_literal(
                            left_type,
                            literal,
                            literal_kind,
                            right.hir_id,
                        );
                    }
                    (None, Some(right_type)) if right_has_error => {
                        let ExprKind::Lit(literal) = left.kind else {
                            return Ok(());
                        };
                        let Some(literal_kind) = primitive_literal_kind(literal) else {
                            return Err(());
                        };
                        match primitive_arithmetic_literal_left_result(
                            operator,
                            literal_kind,
                            right_type,
                        ) {
                            PrimitiveArithmeticResult::Type(expected) => {
                                self.check_annotated_literal(
                                    expected,
                                    literal,
                                    literal_kind,
                                    left.hir_id,
                                );
                            }
                            PrimitiveArithmeticResult::TypeMismatch { expected, found } => {
                                self.errors.push(PrimitiveBodyError {
                                    node: right.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                                });
                            }
                            PrimitiveArithmeticResult::Unsupported => return Err(()),
                        }
                    }
                    _ => {}
                }
            }
            BinOp::Rem => {
                if let (Some(left_type), Some(right_type)) = (
                    self.known_recovery_operand_type(left),
                    self.known_recovery_operand_type(right),
                ) {
                    if !is_arithmetic_primitive(left_type) || !is_arithmetic_primitive(right_type) {
                        return Err(());
                    }
                    if left_type != right_type {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                expected: left_type,
                                found: right_type,
                            },
                        });
                    }
                    if !is_integer_primitive(left_type) {
                        self.report_unsupported_float_remainder(expression.hir_id, left_type);
                    }
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                if let (Some(left_type), Some(right_type)) = (
                    self.known_recovery_operand_type(left),
                    self.known_recovery_operand_type(right),
                ) {
                    match primitive_comparison_result(operator, left_type, right_type) {
                        PrimitiveComparisonResult::Bool => {}
                        PrimitiveComparisonResult::TypeMismatch { expected, found } => {
                            self.errors.push(PrimitiveBodyError {
                                node: right.hir_id,
                                kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                            });
                        }
                        PrimitiveComparisonResult::Unsupported => return Err(()),
                    }
                }
            }
            BinOp::WrapAdd | BinOp::WrapSub | BinOp::WrapMul => {
                if let (Some(left_type), Some(right_type)) = (
                    self.known_recovery_operand_type(left),
                    self.known_recovery_operand_type(right),
                ) {
                    if !supports_primitive_literal(left_type)
                        || !supports_primitive_literal(right_type)
                    {
                        return Err(());
                    }
                    if left_type != right_type && left_type != PrimTy::Char {
                        self.errors.push(PrimitiveBodyError {
                            node: right.hir_id,
                            kind: PrimitiveBodyErrorKind::TypeMismatch {
                                expected: left_type,
                                found: right_type,
                            },
                        });
                    }
                    if !is_integer_primitive(left_type) {
                        self.report_operator_not_supported(
                            expression.hir_id,
                            operator,
                            PrimitiveOperatorOperand::Concrete(left_type),
                        );
                    }
                }
            }
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => {
                let left_type = self.known_recovery_operand_type(left);
                let right_type = self.known_recovery_operand_type(right);
                match (left_type, right_type) {
                    (Some(left_type), Some(right_type)) => {
                        if !supports_primitive_literal(left_type)
                            || !supports_primitive_literal(right_type)
                        {
                            return Err(());
                        }
                        if is_integer_primitive(left_type) || left_type == PrimTy::Byte {
                            if left_type != right_type {
                                self.errors.push(PrimitiveBodyError {
                                    node: right.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                                        expected: left_type,
                                        found: right_type,
                                    },
                                });
                            }
                        } else if matches!(left_type, PrimTy::Bool | PrimTy::F32 | PrimTy::F64) {
                            if left_type != right_type {
                                self.errors.push(PrimitiveBodyError {
                                    node: right.hir_id,
                                    kind: PrimitiveBodyErrorKind::TypeMismatch {
                                        expected: left_type,
                                        found: right_type,
                                    },
                                });
                            }
                            self.report_operator_not_supported(
                                expression.hir_id,
                                operator,
                                PrimitiveOperatorOperand::Concrete(left_type),
                            );
                        } else if left_type == PrimTy::Char {
                            self.errors.push(PrimitiveBodyError {
                                node: expression.hir_id,
                                kind: PrimitiveBodyErrorKind::OperatorTraitNotSupported {
                                    operator,
                                    left: left_type,
                                    right: right_type,
                                },
                            });
                        } else {
                            return Err(());
                        }
                    }
                    (Some(left_type), None) if right_has_error => {
                        if !supports_primitive_literal(left_type) {
                            return Err(());
                        }
                        if matches!(left_type, PrimTy::Bool | PrimTy::F32 | PrimTy::F64) {
                            self.report_operator_not_supported(
                                expression.hir_id,
                                operator,
                                PrimitiveOperatorOperand::Concrete(left_type),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn has_unresolved_error_literal_path(&self, expression: &Expr<'hir>) -> bool {
        let ExprKind::Path(_) = expression.kind else {
            return false;
        };
        self.plain_local_path_binding(expression)
            .and_then(|binding| self.known_bindings.get(&binding).copied())
            .is_some_and(|local_type| match local_type {
                LocalType::ErrorLiteralVariable(id) => self
                    .literal_variables
                    .get(id)
                    .is_some_and(|variable| variable.resolved.is_none()),
                _ => false,
            })
    }

    fn is_supported_error_tainted_binary_shape(
        &self,
        operator: BinOp,
        left: &Expr<'hir>,
        right: &Expr<'hir>,
        left_has_error: bool,
        right_has_error: bool,
    ) -> bool {
        let is_literal = |expression: &Expr<'hir>| {
            matches!(
                expression.kind,
                ExprKind::Lit(literal) if primitive_literal_kind(literal).is_some()
            )
        };
        let primitive_path = |expression: &Expr<'hir>| self.known_recovery_operand_type(expression);
        let literal_kind = |expression: &Expr<'hir>| match expression.kind {
            ExprKind::Lit(literal) => primitive_literal_kind(literal),
            _ => None,
        };
        let clean_operand_is_arithmetic = |expression: &Expr<'hir>| {
            primitive_path(expression).is_some_and(is_arithmetic_primitive)
                || matches!(
                    literal_kind(expression),
                    Some(PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint)
                )
        };
        let clean_operand_is_integer_arithmetic = |expression: &Expr<'hir>| {
            primitive_path(expression).is_some_and(is_integer_primitive)
                || literal_kind(expression) == Some(PrimitiveLiteralKind::Integer)
        };
        let clean_operand_is_shift_value = |expression: &Expr<'hir>| {
            primitive_path(expression).is_some()
                || matches!(
                    literal_kind(expression),
                    Some(PrimitiveLiteralKind::Byte | PrimitiveLiteralKind::Integer)
                )
                || self
                    .unresolved_integer_literal_variable(expression)
                    .is_some()
        };
        let clean_operand_is_shift_count = |expression: &Expr<'hir>| {
            primitive_path(expression).is_some()
                || literal_kind(expression) == Some(PrimitiveLiteralKind::Integer)
                || self
                    .unresolved_integer_literal_variable(expression)
                    .is_some()
        };
        let clean_operand_is_bitwise = |expression: &Expr<'hir>| {
            primitive_path(expression).is_some() || literal_kind(expression).is_some()
        };
        let clean_operand_is_comparable = |expression: &Expr<'hir>| {
            primitive_path(expression).is_some() || literal_kind(expression).is_some()
        };

        let is_supported_operand =
            |expression: &Expr<'hir>| self.is_supported_error_tainted_operand(expression);
        let shape_is_supported = match operator {
            BinOp::And | BinOp::Or => {
                self.error_tainted_logical_operand_shape(left, &is_supported_operand, &is_literal)
                    && self.error_tainted_logical_operand_shape(
                        right,
                        &is_supported_operand,
                        &is_literal,
                    )
            }
            BinOp::Shl | BinOp::Shr => {
                let supported_left_literal = matches!(
                    left.kind,
                    ExprKind::Lit(literal)
                        if matches!(
                            primitive_literal_kind(literal),
                            Some(PrimitiveLiteralKind::Byte | PrimitiveLiteralKind::Integer)
                        )
                );
                let supported_right_literal = matches!(
                    right.kind,
                    ExprKind::Lit(literal)
                        if primitive_literal_kind(literal)
                            == Some(PrimitiveLiteralKind::Integer)
                );
                (is_supported_operand(left) || supported_left_literal)
                    && (is_supported_operand(right) || supported_right_literal)
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                is_supported_operand(left) && is_supported_operand(right)
            }
            BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Div
            | BinOp::Rem
            | BinOp::WrapAdd
            | BinOp::WrapSub
            | BinOp::WrapMul
            | BinOp::BitAnd
            | BinOp::BitOr
            | BinOp::BitXor => is_supported_operand(left) && is_supported_operand(right),
        };
        if !shape_is_supported {
            return false;
        }
        if !left_has_error && !right_has_error {
            return false;
        }
        let error_operand_matches =
            |expression: &Expr<'hir>, has_error: bool, predicate: fn(PrimTy) -> bool| {
                !has_error || primitive_path(expression).map_or(true, predicate)
            };
        match operator {
            BinOp::And | BinOp::Or => [left, right]
                .into_iter()
                .zip([left_has_error, right_has_error])
                .all(|(operand, has_error)| {
                    if has_error {
                        error_operand_matches(operand, true, |ty| {
                            !matches!(
                                primitive_bool_operand_result(ty),
                                PrimitiveBoolOperandResult::Unsupported
                            )
                        })
                    } else {
                        self.error_tainted_clean_logical_operand(operand)
                    }
                }),
            BinOp::Shl | BinOp::Shr => {
                error_operand_matches(left, left_has_error, |_| true)
                    && error_operand_matches(right, right_has_error, |_| true)
                    && (left_has_error || clean_operand_is_shift_value(left))
                    && (right_has_error || clean_operand_is_shift_count(right))
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                error_operand_matches(left, left_has_error, supports_primitive_literal)
                    && error_operand_matches(right, right_has_error, supports_primitive_literal)
                    && (left_has_error || clean_operand_is_arithmetic(left))
                    && (right_has_error || clean_operand_is_arithmetic(right))
            }
            BinOp::WrapAdd | BinOp::WrapSub | BinOp::WrapMul => {
                error_operand_matches(left, left_has_error, supports_primitive_literal)
                    && error_operand_matches(right, right_has_error, supports_primitive_literal)
                    && (left_has_error || clean_operand_is_integer_arithmetic(left))
                    && (right_has_error || clean_operand_is_integer_arithmetic(right))
            }
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => {
                error_operand_matches(left, left_has_error, supports_primitive_literal)
                    && error_operand_matches(right, right_has_error, supports_primitive_literal)
                    && (left_has_error || clean_operand_is_bitwise(left))
                    && (right_has_error || clean_operand_is_bitwise(right))
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                error_operand_matches(left, left_has_error, supports_primitive_literal)
                    && error_operand_matches(right, right_has_error, supports_primitive_literal)
                    && (left_has_error || clean_operand_is_comparable(left))
                    && (right_has_error || clean_operand_is_comparable(right))
            }
        }
    }

    /// Operand admission inside an error-tainted expression: the
    /// checker-side mirror of the driver's
    /// `primitive_nested_operand_shape_is_supported` — literals, local
    /// paths, `self` fields (known or unknown), `not`/`~`/`-` over leaf
    /// operands, and nested binary trees over any primitive-local binary
    /// operator. Calls stay gated: recovery has no call operand types to
    /// evaluate them with.
    fn is_supported_error_tainted_operand(&self, expression: &Expr<'hir>) -> bool {
        match expression.kind {
            ExprKind::Lit(literal) => primitive_literal_kind(literal).is_some(),
            ExprKind::Path(_) => self.check_local_path(expression).is_ok(),
            ExprKind::Field { .. } => {
                self.input
                    .self_field_projections
                    .is_some_and(|fields| fields.contains_key(&expression.hir_id))
                    || self
                        .input
                        .unknown_self_fields
                        .is_some_and(|fields| fields.contains(&expression.hir_id))
            }
            ExprKind::Unary(UnOp::Not, operand) => self.error_tainted_logical_operand_shape(
                operand,
                &|expression| self.is_supported_error_tainted_operand(expression),
                &|expression| {
                    matches!(
                        expression.kind,
                        ExprKind::Lit(literal) if primitive_literal_kind(literal).is_some()
                    )
                },
            ),
            // Mirrors the driver's unary-operand admission exactly:
            // `-` over a local path or a self field, `~` over the same or
            // an integer/byte literal — known fields check directly,
            // unknown fields recover through the field-error diagnostic.
            ExprKind::Unary(UnOp::Neg, operand) => {
                (matches!(operand.kind, ExprKind::Path(_))
                    && self.check_local_path(operand).is_ok())
                    || (matches!(operand.kind, ExprKind::Field { .. })
                        && (self
                            .input
                            .self_field_projections
                            .is_some_and(|fields| fields.contains_key(&operand.hir_id))
                            || self
                                .input
                                .unknown_self_fields
                                .is_some_and(|fields| fields.contains(&operand.hir_id))))
            }
            ExprKind::Unary(UnOp::BitNot, operand) => match operand.kind {
                ExprKind::Lit(literal) => matches!(
                    primitive_literal_kind(literal),
                    Some(PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::Byte)
                ),
                ExprKind::Path(_) => self.check_local_path(operand).is_ok(),
                ExprKind::Field { .. } => {
                    self.input
                        .self_field_projections
                        .is_some_and(|fields| fields.contains_key(&operand.hir_id))
                        || self
                            .input
                            .unknown_self_fields
                            .is_some_and(|fields| fields.contains(&operand.hir_id))
                }
                _ => false,
            },
            ExprKind::Binary(_, left, right) => {
                self.is_supported_error_tainted_operand(left)
                    && self.is_supported_error_tainted_operand(right)
            }
            _ => false,
        }
    }

    // Shape gate for error-tainted `and`/`or` operands, mirroring the nested
    // operand forms `check_logical_operand` admits so a missing-field or
    // otherwise-tainted body keeps its diagnostics instead of falling back
    // to Unsupported.
    fn error_tainted_logical_operand_shape(
        &self,
        operand: &Expr<'hir>,
        is_path_or_unknown_field: &impl Fn(&Expr<'hir>) -> bool,
        is_literal: &impl Fn(&Expr<'hir>) -> bool,
    ) -> bool {
        match operand.kind {
            ExprKind::Path(_) | ExprKind::Field { .. } => is_path_or_unknown_field(operand),
            ExprKind::Lit(Lit::Bool(_)) => true,
            ExprKind::Unary(UnOp::Not, inner) => self.error_tainted_logical_operand_shape(
                inner,
                is_path_or_unknown_field,
                is_literal,
            ),
            ExprKind::Binary(inner_operator, left, right) => match inner_operator {
                BinOp::And | BinOp::Or => {
                    self.error_tainted_logical_operand_shape(
                        left,
                        is_path_or_unknown_field,
                        is_literal,
                    ) && self.error_tainted_logical_operand_shape(
                        right,
                        is_path_or_unknown_field,
                        is_literal,
                    )
                }
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                    (is_path_or_unknown_field(left) && is_path_or_unknown_field(right))
                        || (is_path_or_unknown_field(left) && is_literal(right))
                        || (is_literal(left) && is_path_or_unknown_field(right))
                }
                _ => false,
            },
            _ => false,
        }
    }

    // Whether a clean (error-free) operand of an error-tainted `and`/`or`
    // still produces `Bool` during recovery checking, mirroring the nested
    // operand forms the primary checker admits.
    fn error_tainted_clean_logical_operand(&self, operand: &Expr<'hir>) -> bool {
        // A clean operand already evaluated through
        // `check_operand_local_type` answers from its recorded result
        // type — a comparison is `Bool` even when its leaves keep
        // unresolved literal variables.
        if let Some(operand_type) = self.known_recovery_operand_type(operand) {
            return !matches!(
                primitive_bool_operand_result(operand_type),
                PrimitiveBoolOperandResult::Unsupported
            );
        }
        match operand.kind {
            ExprKind::Lit(Lit::Bool(_)) => true,
            ExprKind::Unary(UnOp::Not, inner) => self.error_tainted_clean_logical_operand(inner),
            ExprKind::Binary(inner_operator, left, right)
                if matches!(inner_operator, BinOp::And | BinOp::Or) =>
            {
                self.error_tainted_clean_logical_operand(left)
                    && self.error_tainted_clean_logical_operand(right)
            }
            ExprKind::Binary(inner_operator, left, right)
                if matches!(
                    inner_operator,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) =>
            {
                let comparable = |expression: &Expr<'hir>| {
                    self.known_recovery_operand_type(expression).is_some()
                        || matches!(
                            expression.kind,
                            ExprKind::Lit(literal) if primitive_literal_kind(literal).is_some()
                        )
                };
                comparable(left) && comparable(right)
            }
            _ => match self.known_recovery_operand_type(operand) {
                Some(ty) => !matches!(
                    primitive_bool_operand_result(ty),
                    PrimitiveBoolOperandResult::Unsupported
                ),
                None => false,
            },
        }
    }

    // Diagnostics for operands of an error-tainted `and`/`or`, mirroring the
    // primary `check_logical`/`check_comparison` diag for each nested leaf the
    // early-returning primary checker never reached.
    fn check_error_tainted_logical_operand(&mut self, operand: &Expr<'hir>) -> Result<(), ()> {
        match operand.kind {
            ExprKind::Lit(Lit::Bool(_)) => Ok(()),
            ExprKind::Unary(UnOp::Not, inner) => self.check_error_tainted_logical_operand(inner),
            ExprKind::Binary(inner_operator, left, right)
                if matches!(inner_operator, BinOp::And | BinOp::Or) =>
            {
                self.check_error_tainted_logical_operand(left)?;
                self.check_error_tainted_logical_operand(right)
            }
            ExprKind::Binary(inner_operator, left, right)
                if matches!(
                    inner_operator,
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
                ) =>
            {
                let operand_type = |expression: &Expr<'hir>| match expression.kind {
                    ExprKind::Lit(Lit::Bool(_)) => Some(PrimTy::Bool),
                    _ => self.known_recovery_operand_type(expression),
                };
                if let (Some(left_type), Some(right_type)) =
                    (operand_type(left), operand_type(right))
                {
                    match primitive_comparison_result(inner_operator, left_type, right_type) {
                        PrimitiveComparisonResult::Bool => {}
                        PrimitiveComparisonResult::TypeMismatch { expected, found } => {
                            self.errors.push(PrimitiveBodyError {
                                node: right.hir_id,
                                kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
                            });
                        }
                        PrimitiveComparisonResult::Unsupported => return Err(()),
                    }
                }
                Ok(())
            }
            _ => {
                if let Some(operand_type) = self.known_recovery_operand_type(operand) {
                    match primitive_bool_operand_result(operand_type) {
                        PrimitiveBoolOperandResult::Bool => {}
                        PrimitiveBoolOperandResult::TypeMismatch { found } => {
                            self.errors.push(PrimitiveBodyError {
                                node: operand.hir_id,
                                kind: PrimitiveBodyErrorKind::TypeMismatch {
                                    expected: PrimTy::Bool,
                                    found,
                                },
                            });
                        }
                        PrimitiveBoolOperandResult::Unsupported => return Err(()),
                    }
                }
                Ok(())
            }
        }
    }

    /// The id of an unresolved integer literal variable recorded for an
    /// evaluated operand — e.g. `1 + 2` in shift-count position.
    fn unresolved_integer_literal_variable(&self, expression: &Expr<'hir>) -> Option<usize> {
        let LocalType::LiteralVariable(id) = self
            .expression_type_candidates
            .borrow()
            .get(&expression.hir_id)
            .copied()?
        else {
            return None;
        };
        let variable = self.literal_variables.get(id)?;
        if variable.kind == PrimitiveLiteralKind::Integer && variable.resolved.is_none() {
            Some(id)
        } else {
            None
        }
    }

    fn known_recovery_operand_type(&self, expression: &Expr<'hir>) -> Option<PrimTy> {
        match expression.kind {
            ExprKind::Path(_) => self
                .check_local_path(expression)
                .ok()
                .and_then(|local_type| match local_type {
                    LocalType::Error(found) => found,
                    LocalType::ErrorLiteralVariable(id) => self.literal_variables.get(id)?.resolved,
                    _ => self.concrete_local_type(local_type),
                }),
            ExprKind::Field { .. } => self
                .input
                .self_field_projections
                .and_then(|fields| fields.get(&expression.hir_id))
                .copied(),
            _ => self
                .expression_type_candidates
                .borrow()
                .get(&expression.hir_id)
                .copied()
                .and_then(|local_type| self.concrete_local_type(local_type)),
        }
    }

    fn check_concrete_tail_type(&mut self, found: PrimTy, expected: PrimTy, node: HirId) {
        // C-Never: a diverging expression types as `Never` and coerces
        // to every expectation — `panic()`/`unreachable()` or a
        // `return`/`break` in tail position satisfy any return type.
        if found != expected && found != PrimTy::Never {
            self.errors.push(PrimitiveBodyError {
                node,
                kind: PrimitiveBodyErrorKind::TypeMismatch { expected, found },
            });
        }
    }

    fn add_integer_literal_constraint(
        &mut self,
        id: usize,
        literal: Lit<'hir>,
        origin: HirId,
    ) -> Result<(), ()> {
        if primitive_literal_kind(literal) != Some(PrimitiveLiteralKind::Integer) {
            return Err(());
        }
        let Some(variable) = self.literal_variables.get(id) else {
            return Err(());
        };
        if variable.kind != PrimitiveLiteralKind::Integer || variable.resolved.is_some() {
            return Err(());
        }
        if variable.additional_site.is_none() {
            self.literal_variables[id].additional_site = Some(LiteralSite { literal, origin });
            return Ok(());
        }
        // A third and further constraint sites join the group as merge
        // children — `1 + join(2, 3)` and three-or-more-site `match` joins
        // keep every literal in one resolution group.
        let local_type =
            self.local_type_for_unannotated_literal(literal, PrimitiveLiteralKind::Integer, origin);
        let LocalType::LiteralVariable(site) = local_type else {
            return Err(());
        };
        self.merge_literal_variables(id, site)
    }

    fn add_float_literal_constraint(
        &mut self,
        id: usize,
        literal: Lit<'hir>,
        origin: HirId,
    ) -> Result<(), ()> {
        if primitive_literal_kind(literal) != Some(PrimitiveLiteralKind::FloatingPoint) {
            return Err(());
        }
        let Some(variable) = self.literal_variables.get(id) else {
            return Err(());
        };
        if variable.kind != PrimitiveLiteralKind::FloatingPoint || variable.resolved.is_some() {
            return Err(());
        }
        if variable.additional_site.is_none() {
            self.literal_variables[id].additional_site = Some(LiteralSite { literal, origin });
            return Ok(());
        }
        let local_type = self.local_type_for_unannotated_literal(
            literal,
            PrimitiveLiteralKind::FloatingPoint,
            origin,
        );
        let LocalType::LiteralVariable(site) = local_type else {
            return Err(());
        };
        self.merge_literal_variables(id, site)
    }

    /// Links `other` into `id` so both resolve to one type — the merge an
    /// `x + y`-style operand pair needs. Same-kind unresolved variables
    /// only; a variable joins at most one parent and chains resolve
    /// recursively, so merges stay acyclic.
    fn merge_literal_variables(&mut self, id: usize, other: usize) -> Result<(), ()> {
        // Merge children link upward, so both ids are normalized to their
        // group roots first — reusing a merged variable (`x = y; z = y`,
        // `x + y` twice) merges into its group instead of being refused.
        let id = self.literal_variable_group_root(id);
        let other = self.literal_variable_group_root(other);
        if id == other {
            return Ok(());
        }
        let Some(variable) = self.literal_variables.get(id) else {
            return Err(());
        };
        let Some(other_variable) = self.literal_variables.get(other) else {
            return Err(());
        };
        if variable.kind != other_variable.kind
            || variable.resolved.is_some()
            || other_variable.resolved.is_some()
            || other_variable.merged_with.is_some()
        {
            return Err(());
        }
        // `other` may not be an ancestor of `id` — linking it back would
        // close a `a += b; b += a` cycle and infinite-loop resolution.
        let mut cursor = variable.merged_with;
        while let Some(parent) = cursor {
            if parent == other {
                return Err(());
            }
            cursor = self
                .literal_variables
                .get(parent)
                .and_then(|ancestor| ancestor.merged_with);
        }
        self.literal_variables[other].merged_with = Some(id);
        Ok(())
    }

    /// The variable's merge-group root — merge children chain upward.
    fn literal_variable_group_root(&self, mut id: usize) -> usize {
        while let Some(parent) = self
            .literal_variables
            .get(id)
            .and_then(|variable| variable.merged_with)
        {
            id = parent;
        }
        id
    }

    /// The resolved type of the variable's merge group, if any.
    fn literal_variable_group_type(&self, id: usize) -> Option<PrimTy> {
        self.literal_variables
            .get(self.literal_variable_group_root(id))
            .and_then(|variable| variable.resolved)
    }

    fn resolve_literal_variable(&mut self, id: usize, expected: PrimTy) -> Result<(), ()> {
        // A merge child resolves through its parent so the whole group ends
        // up with one type.
        if let Some(parent) = self
            .literal_variables
            .get(id)
            .and_then(|variable| variable.merged_with)
        {
            return self.resolve_literal_variable(parent, expected);
        }
        self.resolve_literal_variable_direct(id, expected)
    }

    /// Resolves `id` itself and every merge child below it — children call
    /// this directly rather than `resolve_literal_variable` so their
    /// `merged_with` redirect does not re-enter the parent resolution.
    fn resolve_literal_variable_direct(&mut self, id: usize, expected: PrimTy) -> Result<(), ()> {
        let symbols = self.input.symbols;
        let pointer_width = self.input.pointer_width;
        let errors = &mut self.errors;
        let Some(variable) = self.literal_variables.get_mut(id) else {
            return Err(());
        };
        if let Some(resolved) = variable.resolved {
            // Re-resolution to the same type is a no-op: an intervening
            // constraint site (e.g. a call argument inside `x + id(x)`)
            // may already have fixed the group to the demanded type.
            return if resolved == expected {
                Ok(())
            } else {
                Err(())
            };
        }
        if !literal_family_accepts(variable.kind, expected) {
            return Err(());
        }
        variable.resolved = Some(expected);
        if check_primitive_literal(expected, variable.literal, symbols, pointer_width)
            == PrimitiveLiteralResult::OutOfRange
        {
            errors.push(PrimitiveBodyError {
                node: variable.origin,
                kind: PrimitiveBodyErrorKind::LiteralOutOfRange {
                    expected,
                    found: variable.kind,
                },
            });
        }
        if let Some(site) = variable.additional_site {
            if check_primitive_literal(expected, site.literal, symbols, pointer_width)
                == PrimitiveLiteralResult::OutOfRange
            {
                errors.push(PrimitiveBodyError {
                    node: site.origin,
                    kind: PrimitiveBodyErrorKind::LiteralOutOfRange {
                        expected,
                        found: variable.kind,
                    },
                });
            }
        }
        // A merged variable resolves to its parent's type; chains are
        // shallow so recursion is fine.
        let children: Vec<usize> = (0..self.literal_variables.len())
            .filter(|index| self.literal_variables[*index].merged_with == Some(id))
            .collect();
        for child in children {
            self.resolve_literal_variable_direct(child, expected)?;
        }
        Ok(())
    }

    fn default_unresolved_literals(&mut self, literal_floor: usize) {
        let symbols = self.input.symbols;
        let pointer_width = self.input.pointer_width;
        let mut deferred_errors = Vec::new();
        let mut deferred_operator_errors = Vec::new();
        let variable_count = self.literal_variables.len();
        // Literal variables carried as an enclosing loop's `β` outlive the
        // inner statement blocks they were written in — a `break 1` in one
        // `if` branch must stay unresolved until the loop itself ends so a
        // later `break 2` can still merge into it. The loop's own frame is
        // popped before its floor defaults, so each `β` lands exactly at
        // its loop's end.
        // Composite `β` carries its literal leaves inside the interned
        // shape — `break (1, 2)` must keep both leaf variables
        // unresolved past the loop boundary so `let t = loop { .. }`
        // can resolve `t.0` at its use sites exactly like a scalar
        // `break 1` does. Collect them alongside the scalar `β`
        // variables.
        let mut loop_break_variables: HashSet<usize> = self
            .loop_stack
            .iter()
            .filter_map(|frame| match frame.break_state {
                LoopBreakState::LiteralVariable(id) => Some(id),
                _ => None,
            })
            .collect();
        for frame in &self.loop_stack {
            if let LoopBreakState::Composite(composite) = frame.break_state {
                let mut stack = vec![composite];
                while let Some(index) = stack.pop() {
                    match self.composite_types.get(index) {
                        Some(CompositeType::Tuple(elements)) => {
                            for element in elements {
                                match element {
                                    LocalType::LiteralVariable(id)
                                    | LocalType::ErrorLiteralVariable(id) => {
                                        loop_break_variables.insert(*id);
                                    }
                                    LocalType::Composite(inner) => stack.push(*inner),
                                    _ => {}
                                }
                            }
                        }
                        Some(CompositeType::Array { elem, .. }) => match elem {
                            LocalType::LiteralVariable(id)
                            | LocalType::ErrorLiteralVariable(id) => {
                                loop_break_variables.insert(*id);
                            }
                            LocalType::Composite(inner) => stack.push(*inner),
                            _ => {}
                        },
                        None => {}
                    }
                }
            }
        }
        for index in literal_floor..variable_count {
            // Merge children are handled through their group's root — the
            // root may come after a child (the right operand of `x + y`
            // merges under the left), so a per-index visit would either
            // default a child alone (leaving its parent unresolved) or
            // skip its deferred diagnostics when the group resolves at a
            // later index.
            if self.literal_variables[index].merged_with.is_some() {
                continue;
            }
            let mut group = vec![index];
            let mut cursor = 0;
            while cursor < group.len() {
                let parent = group[cursor];
                cursor += 1;
                group.extend(
                    (0..variable_count)
                        .filter(|i| self.literal_variables[*i].merged_with == Some(parent)),
                );
            }
            group.sort_unstable();
            if group
                .iter()
                .any(|member| loop_break_variables.contains(member))
            {
                continue;
            }
            if self.literal_variables[index].resolved.is_none() {
                // A group straddling the floor stays unresolved — the
                // member below the floor may still be constrained by a
                // later site (a loop-local `n += x` must not default
                // the outer `x`).
                if group.iter().any(|member| *member < literal_floor) {
                    continue;
                }
                for member in &group {
                    let variable = &mut self.literal_variables[*member];
                    let expected = match variable.kind {
                        PrimitiveLiteralKind::Integer => PrimTy::I64,
                        PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
                        PrimitiveLiteralKind::Bool
                        | PrimitiveLiteralKind::Byte
                        | PrimitiveLiteralKind::Character => unreachable!(),
                    };
                    variable.resolved = Some(expected);
                    if check_primitive_literal(expected, variable.literal, symbols, pointer_width)
                        == PrimitiveLiteralResult::OutOfRange
                    {
                        deferred_errors.push(PrimitiveBodyError {
                            node: variable.origin,
                            kind: PrimitiveBodyErrorKind::LiteralOutOfRange {
                                expected,
                                found: variable.kind,
                            },
                        });
                    }
                    if let Some(site) = variable.additional_site {
                        if check_primitive_literal(expected, site.literal, symbols, pointer_width)
                            == PrimitiveLiteralResult::OutOfRange
                        {
                            deferred_errors.push(PrimitiveBodyError {
                                node: site.origin,
                                kind: PrimitiveBodyErrorKind::LiteralOutOfRange {
                                    expected,
                                    found: variable.kind,
                                },
                            });
                        }
                    }
                }
            }
            for member in group {
                // Group members below this block's literal floor emit
                // their deferred diagnostics in the enclosing block's
                // pass, which visits the group again.
                if member < literal_floor {
                    continue;
                }
                let variable = &mut self.literal_variables[member];
                if let Some(right) = variable.resolved {
                    // Each enclosing block pass revisits the group, so the
                    // pending sites are consumed as they emit — a variable
                    // resolved in an inner pass must not emit again when
                    // the outer block's pass visits it.
                    let pending_operator_traits =
                        std::mem::take(&mut variable.pending_operator_traits);
                    let pending_neg_traits = std::mem::take(&mut variable.pending_neg_traits);
                    deferred_operator_errors.extend(pending_operator_traits.iter().map(|site| {
                        (
                            site.diagnostic_index,
                            PrimitiveBodyError {
                                node: site.expression,
                                kind: PrimitiveBodyErrorKind::DeferredOperatorTraitNotSupported {
                                    operator: site.operator,
                                    left: PrimTy::Char,
                                    right,
                                },
                            },
                        )
                    }));
                    deferred_operator_errors.extend(
                        pending_neg_traits
                            .iter()
                            .filter(|_| !is_neg_primitive(right))
                            .map(|site| {
                                (
                                    site.diagnostic_index,
                                    PrimitiveBodyError {
                                        node: site.expression,
                                        kind: PrimitiveBodyErrorKind::UnaryOperatorNotSupported {
                                            operator: UnOp::Neg,
                                            operand: right,
                                        },
                                    },
                                )
                            }),
                    );
                }
            }
        }
        self.errors.extend(deferred_errors);
        deferred_operator_errors.sort_by_key(|(index, _)| *index);
        for (index, error) in deferred_operator_errors {
            self.errors.insert(index.min(self.errors.len()), error);
        }
    }

    // A path or member expression the driver resolved to a `const`
    // item (`LIMIT`, `helper2.LIMIT`) stands in for its declared type.
    fn const_path_local_type(&self, expression: &Expr<'hir>) -> Option<LocalType> {
        self.input
            .const_path_types
            .and_then(|types| types.get(&expression.hir_id))
            .map(|ty| match ty {
                ConstPathType::Primitive(primitive) => LocalType::Concrete(*primitive),
                ConstPathType::Str => LocalType::Str,
            })
    }

    fn check_local_path(&self, expression: &Expr<'hir>) -> Result<LocalType, ()> {
        if let Some(local_type) = self.const_path_local_type(expression) {
            self.record_expression_type(expression.hir_id, local_type);
            return Ok(local_type);
        }
        let local_type = self.resolve_local_path(expression)?;
        let binding = self.plain_local_path_binding(expression).ok_or(())?;
        if self.trusted_bindings.contains(&binding) {
            self.record_expression_type(expression.hir_id, local_type);
        }
        Ok(local_type)
    }

    // A binary operand that is not a plain path evaluates like the
    // desugared `let t = e` binding its subtree stands for.
    fn check_operand_local_type(&mut self, expression: &'hir Expr<'hir>) -> Result<LocalType, ()> {
        // Literal operands stay on the literal-specific branches: an
        // `Err` here is how those branches tell literals from paths.
        if matches!(expression.kind, ExprKind::Lit(_)) {
            return Err(());
        }
        match self.check_local_path(expression) {
            Ok(local_type) => Ok(local_type),
            Err(()) => {
                // A member const (`helper2.LIMIT`) is a `Field` operand —
                // its driver-resolved type stands in directly.
                if let Some(local_type) = self.const_path_local_type(expression) {
                    self.record_expression_type(expression.hir_id, local_type);
                    return Ok(local_type);
                }
                // A keyed unit-variant operand — bare `None` or the
                // qualified `Option.None` spelling — types as its enum's
                // nominal identity without needing an annotation: a unit
                // variant carries no payload, so there is no instantiation
                // to infer. `rejection_reason(...) == None` compares the
                // operands through exactly this path.
                if let Some(def) = self
                    .input
                    .enum_unit_variant_sites
                    .and_then(|sites| sites.get(&expression.hir_id))
                    .copied()
                {
                    let local_type = LocalType::Nominal(def);
                    self.record_expression_type(expression.hir_id, local_type);
                    return Ok(local_type);
                }
                // A nested operand can be reached through several operand
                // checks (e.g. once per comparison loop iteration); reuse
                // the recorded type so a literal group created by the first
                // evaluation is not orphaned by a second one.
                if let Some(local_type) = self
                    .expression_type_candidates
                    .borrow()
                    .get(&expression.hir_id)
                    .copied()
                {
                    return Ok(local_type);
                }
                let local_type = self
                    .check_initializer_value(expression, None)
                    .map(|check| check.local_type)?;
                self.record_expression_type(expression.hir_id, local_type);
                Ok(local_type)
            }
        }
    }

    fn resolve_local_path(&self, expression: &Expr<'hir>) -> Result<LocalType, ()> {
        let ExprKind::Path(path) = expression.kind else {
            return Err(());
        };
        let plain = path.root == PathRoot::Plain
            && path.segments.len() == 1
            && path.segments[0].args.is_none();
        let self_value = path.root == PathRoot::SelfValue && path.segments.is_empty();
        if !plain && !self_value {
            return Err(());
        }

        let Some(binding) = self.plain_local_path_binding(expression) else {
            return Err(());
        };
        let Some(local_type) = self.known_bindings.get(&binding).copied() else {
            return Err(());
        };
        Ok(local_type)
    }

    fn is_eligible_unannotated_literal_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.direct_unannotated_integer_literals.contains(&binding)
                    || self.unannotated_integer_literal_aliases.contains(&binding)
                    || self.direct_unannotated_float_literals.contains(&binding)
                    || self.unannotated_float_literal_aliases.contains(&binding)
            })
    }

    fn is_eligible_resolved_computed_literal_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| self.resolved_computed_literal_paths.contains(&binding))
    }

    fn is_eligible_unannotated_integer_bitwise_pair_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_bitwise_pair_paths
                    .contains(&binding)
            })
    }

    fn is_eligible_unannotated_integer_addition_pair_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_addition_pair_paths
                    .contains(&binding)
            })
    }

    fn is_eligible_unannotated_integer_subtraction_pair_path(
        &self,
        expression: &Expr<'hir>,
    ) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_subtraction_pair_paths
                    .contains(&binding)
            })
    }

    fn is_eligible_unannotated_integer_multiplication_pair_path(
        &self,
        expression: &Expr<'hir>,
    ) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_multiplication_pair_paths
                    .contains(&binding)
            })
    }

    fn is_eligible_unannotated_integer_division_pair_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_division_pair_paths
                    .contains(&binding)
            })
    }

    fn is_eligible_unannotated_integer_remainder_pair_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_remainder_pair_paths
                    .contains(&binding)
            })
    }

    fn is_eligible_unannotated_integer_wrapping_pair_path(&self, expression: &Expr<'hir>) -> bool {
        self.plain_local_path_binding(expression)
            .is_some_and(|binding| {
                self.unannotated_integer_wrapping_pair_paths
                    .contains(&binding)
            })
    }

    fn plain_local_path_binding(&self, expression: &Expr<'hir>) -> Option<BindingId> {
        let ExprKind::Path(path) = expression.kind else {
            return None;
        };
        // A `self` value path resolves to the receiver binding with
        // zero segments — the driver keys the map by hir id either
        // way, so both shapes read the same entry.
        let plain = path.root == PathRoot::Plain
            && path.segments.len() == 1
            && path.segments[0].args.is_none();
        let self_value = path.root == PathRoot::SelfValue && path.segments.is_empty();
        if !plain && !self_value {
            return None;
        }
        self.input.local_paths.get(&path.hir_id).copied()
    }
}

/// The inherent method signature the primitive body checker keys for a
/// receiver of type `prim` — integer, float, and byte/char tables
/// composed exactly like the checker's own dispatch (spec §16.8). The
/// `-> Str` body mirror indexes primitive-method call sites through
/// this table so signed-call validation validates arity, argument
/// types, and output families identically in both checkers. Methods
/// outside the tables — trait-provided or unimplemented inherent ones
/// — return `None` here exactly like they miss the checker's dispatch.
pub fn primitive_inherent_method_signature(
    prim: PrimTy,
    name: &str,
) -> Option<(Vec<PrimTy>, PrimTy)> {
    FnCtxt::integer_method_signature(prim, name)
        .or_else(|| FnCtxt::float_method_signature(prim, name))
        .or_else(|| FnCtxt::byte_char_method_signature(prim, name))
}

fn collect_primitive_expression_nodes<'hir>(
    expression: &'hir Expr<'hir>,
    nodes: &mut HashMap<HirId, Expr<'hir>>,
) {
    nodes.insert(expression.hir_id, *expression);
    match expression.kind {
        ExprKind::Block(block) => collect_primitive_block_nodes(block, nodes),
        ExprKind::If { cond, then, els } => {
            collect_primitive_expression_nodes(cond, nodes);
            collect_primitive_block_nodes(then, nodes);
            if let Some(els) = els {
                collect_primitive_expression_nodes(els, nodes);
            }
        }
        ExprKind::Match {
            scrutinee, arms, ..
        } => {
            collect_primitive_expression_nodes(scrutinee, nodes);
            for arm in arms {
                if let Some(guard) = arm.guard {
                    collect_primitive_expression_nodes(guard, nodes);
                }
                collect_primitive_expression_nodes(arm.body, nodes);
            }
        }
        ExprKind::Loop { body, .. } => collect_primitive_block_nodes(body, nodes),
        ExprKind::Break {
            value: Some(value), ..
        } => collect_primitive_expression_nodes(value, nodes),
        ExprKind::Field { base, .. }
        | ExprKind::TupleField { base, .. }
        | ExprKind::Unary(_, base)
        | ExprKind::Borrow(_, base)
        | ExprKind::Try(base)
        | ExprKind::Await(base)
        | ExprKind::Return(Some(base)) => collect_primitive_expression_nodes(base, nodes),
        ExprKind::Binary(_, left, right) | ExprKind::Index(left, right) => {
            collect_primitive_expression_nodes(left, nodes);
            collect_primitive_expression_nodes(right, nodes);
        }
        ExprKind::Tuple(elements) | ExprKind::Array(elements) => {
            for element in elements {
                collect_primitive_expression_nodes(element, nodes);
            }
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(start) = start {
                collect_primitive_expression_nodes(start, nodes);
            }
            if let Some(end) = end {
                collect_primitive_expression_nodes(end, nodes);
            }
        }
        ExprKind::FormatString(pieces) => {
            for piece in pieces {
                if let FmtPiece::Arg { expr, .. } = piece {
                    collect_primitive_expression_nodes(expr, nodes);
                }
            }
        }
        ExprKind::AsCast { operand, .. } => collect_primitive_expression_nodes(operand, nodes),
        ExprKind::Call { callee, args, base } => {
            collect_primitive_expression_nodes(callee, nodes);
            for argument in args {
                collect_primitive_expression_nodes(argument.expr, nodes);
            }
            if let Some(base) = base {
                collect_primitive_expression_nodes(base, nodes);
            }
        }
        ExprKind::ContractOld { args, base } => {
            for argument in args {
                collect_primitive_expression_nodes(argument.expr, nodes);
            }
            if let Some(base) = base {
                collect_primitive_expression_nodes(base, nodes);
            }
        }
        _ => {}
    }
}

/// Shallow collection for projection-base validation: nested blocks,
/// `if`/`match` branch bodies, and loop bodies introduce their own
/// binding scopes, so projections inside them validate when the checker
/// reaches those positions — collecting them here would validate branch
/// interiors before their own `let` bindings exist.
fn collect_primitive_expression_nodes_shallow<'hir>(
    expression: &'hir Expr<'hir>,
    nodes: &mut HashMap<HirId, Expr<'hir>>,
) {
    nodes.insert(expression.hir_id, *expression);
    match expression.kind {
        ExprKind::Block(_) | ExprKind::Loop { .. } => {}
        ExprKind::If { cond, els, .. } => {
            collect_primitive_expression_nodes_shallow(cond, nodes);
            if let Some(els) = els {
                collect_primitive_expression_nodes_shallow(els, nodes);
            }
        }
        ExprKind::Match {
            scrutinee, arms, ..
        } => {
            collect_primitive_expression_nodes_shallow(scrutinee, nodes);
            for arm in arms {
                if let Some(guard) = arm.guard {
                    collect_primitive_expression_nodes_shallow(guard, nodes);
                }
            }
        }
        ExprKind::Break {
            value: Some(value), ..
        } => collect_primitive_expression_nodes_shallow(value, nodes),
        ExprKind::Field { base, .. }
        | ExprKind::TupleField { base, .. }
        | ExprKind::Unary(_, base)
        | ExprKind::Borrow(_, base)
        | ExprKind::Try(base)
        | ExprKind::Await(base)
        | ExprKind::Return(Some(base)) => collect_primitive_expression_nodes_shallow(base, nodes),
        ExprKind::Binary(_, left, right) | ExprKind::Index(left, right) => {
            collect_primitive_expression_nodes_shallow(left, nodes);
            collect_primitive_expression_nodes_shallow(right, nodes);
        }
        ExprKind::Tuple(elements) | ExprKind::Array(elements) => {
            for element in elements {
                collect_primitive_expression_nodes_shallow(element, nodes);
            }
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(start) = start {
                collect_primitive_expression_nodes_shallow(start, nodes);
            }
            if let Some(end) = end {
                collect_primitive_expression_nodes_shallow(end, nodes);
            }
        }
        ExprKind::FormatString(pieces) => {
            for piece in pieces {
                if let FmtPiece::Arg { expr, .. } = piece {
                    collect_primitive_expression_nodes_shallow(expr, nodes);
                }
            }
        }
        ExprKind::AsCast { operand, .. } => {
            collect_primitive_expression_nodes_shallow(operand, nodes)
        }
        ExprKind::Call { callee, args, base } => {
            collect_primitive_expression_nodes_shallow(callee, nodes);
            for argument in args {
                collect_primitive_expression_nodes_shallow(argument.expr, nodes);
            }
            if let Some(base) = base {
                collect_primitive_expression_nodes_shallow(base, nodes);
            }
        }
        ExprKind::ContractOld { args, base } => {
            for argument in args {
                collect_primitive_expression_nodes_shallow(argument.expr, nodes);
            }
            if let Some(base) = base {
                collect_primitive_expression_nodes_shallow(base, nodes);
            }
        }
        _ => {}
    }
}

fn collect_primitive_block_nodes<'hir>(
    block: &'hir Block<'hir>,
    nodes: &mut HashMap<HirId, Expr<'hir>>,
) {
    for stmt in block.stmts {
        match stmt.kind {
            StmtKind::Let { init, .. } | StmtKind::Expr(init) => {
                collect_primitive_expression_nodes(init, nodes)
            }
            StmtKind::Assert { cond, msg, .. } => {
                collect_primitive_expression_nodes(cond, nodes);
                if let Some(msg) = msg {
                    collect_primitive_expression_nodes(msg, nodes);
                }
            }
            StmtKind::Assign { lhs, rhs } | StmtKind::AssignOp { lhs, rhs, .. } => {
                collect_primitive_expression_nodes(lhs, nodes);
                collect_primitive_expression_nodes(rhs, nodes);
            }
        };
    }
    if let Some(tail) = block.tail {
        collect_primitive_expression_nodes(tail, nodes);
    }
}

fn pattern_has_error_node(
    pattern: &sai_hir::patterns::Pat<'_>,
    error_nodes: &HashSet<HirId>,
) -> bool {
    if error_nodes.contains(&pattern.hir_id) {
        return true;
    }
    match pattern.kind {
        PatKind::Tuple(elements) | PatKind::Or(elements) => elements
            .iter()
            .any(|element| pattern_has_error_node(element, error_nodes)),
        PatKind::Ctor {
            args: Some(args), ..
        }
        | PatKind::ImplicitMember {
            args: Some(args), ..
        } => args
            .iter()
            .any(|arg| pattern_has_error_node(arg.pat, error_nodes)),
        PatKind::Ctor { path, .. } => error_nodes.contains(&path.hir_id),
        PatKind::Binding { sub: Some(sub), .. } => pattern_has_error_node(sub, error_nodes),
        PatKind::Range { start, end, .. } => [start, end].into_iter().flatten().any(
            |bound| matches!(bound, PatRangeEnd::Path(path) if error_nodes.contains(&path.hir_id)),
        ),
        _ => false,
    }
}

fn expression_has_primitive_result_taint(
    expression: &Expr<'_>,
    error_nodes: &HashSet<HirId>,
    unknown_self_fields: Option<&HashSet<HirId>>,
    local_paths: &HashMap<HirId, BindingId>,
    tainted_bindings: &HashSet<BindingId>,
) -> bool {
    error_nodes.contains(&expression.hir_id)
        || unknown_self_fields.is_some_and(|fields| fields.contains(&expression.hir_id))
        || match expression.kind {
            ExprKind::Path(path) => local_paths
                .get(&path.hir_id)
                .is_some_and(|binding| tainted_bindings.contains(binding)),
            ExprKind::Field { base, .. }
            | ExprKind::TupleField { base, .. }
            | ExprKind::Unary(_, base)
            | ExprKind::Borrow(_, base)
            | ExprKind::Try(base)
            | ExprKind::Await(base)
            | ExprKind::Return(Some(base)) => expression_has_primitive_result_taint(
                base,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            ),
            ExprKind::Binary(_, left, right) | ExprKind::Index(left, right) => {
                expression_has_primitive_result_taint(
                    left,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                ) || expression_has_primitive_result_taint(
                    right,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                )
            }
            ExprKind::Call { callee, args, base } => {
                expression_has_primitive_result_taint(
                    callee,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                ) || args.iter().any(|argument| {
                    expression_has_primitive_result_taint(
                        argument.expr,
                        error_nodes,
                        unknown_self_fields,
                        local_paths,
                        tainted_bindings,
                    )
                }) || base.is_some_and(|base| {
                    expression_has_primitive_result_taint(
                        base,
                        error_nodes,
                        unknown_self_fields,
                        local_paths,
                        tainted_bindings,
                    )
                })
            }
            ExprKind::Block(block) => block_has_primitive_result_taint(
                block,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            ),
            ExprKind::If { cond, then, els } => {
                expression_has_primitive_result_taint(
                    cond,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                ) || block_has_primitive_result_taint(
                    then,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                ) || els.is_some_and(|els| {
                    expression_has_primitive_result_taint(
                        els,
                        error_nodes,
                        unknown_self_fields,
                        local_paths,
                        tainted_bindings,
                    )
                })
            }
            // Loop bodies carry the taint of their statements and exits —
            // an errored `break` value must taint the result like a body
            // error does.
            ExprKind::Loop { body, .. } => block_has_primitive_result_taint(
                body,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            ),
            ExprKind::Break {
                value: Some(value), ..
            } => expression_has_primitive_result_taint(
                value,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            ),
            // An error on a pattern, guard, scrutinee, or arm body taints the
            // whole `match` result — otherwise the recorded tail type stays
            // published as trustworthy.
            ExprKind::Match {
                scrutinee, arms, ..
            } => {
                expression_has_primitive_result_taint(
                    scrutinee,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                ) || arms.iter().any(|arm| {
                    pattern_has_error_node(arm.pat, error_nodes)
                        || arm.guard.is_some_and(|guard| {
                            expression_has_primitive_result_taint(
                                guard,
                                error_nodes,
                                unknown_self_fields,
                                local_paths,
                                tainted_bindings,
                            )
                        })
                        || expression_has_primitive_result_taint(
                            arm.body,
                            error_nodes,
                            unknown_self_fields,
                            local_paths,
                            tainted_bindings,
                        )
                })
            }
            _ => false,
        }
}

fn block_has_primitive_result_taint(
    block: &Block<'_>,
    error_nodes: &HashSet<HirId>,
    unknown_self_fields: Option<&HashSet<HirId>>,
    local_paths: &HashMap<HirId, BindingId>,
    tainted_bindings: &HashSet<BindingId>,
) -> bool {
    block.stmts.iter().any(|stmt| match stmt.kind {
        StmtKind::Let { init, .. } | StmtKind::Expr(init) => expression_has_primitive_result_taint(
            init,
            error_nodes,
            unknown_self_fields,
            local_paths,
            tainted_bindings,
        ),
        StmtKind::Assert { cond, msg, .. } => {
            expression_has_primitive_result_taint(
                cond,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            ) || msg.is_some_and(|msg| {
                expression_has_primitive_result_taint(
                    msg,
                    error_nodes,
                    unknown_self_fields,
                    local_paths,
                    tainted_bindings,
                )
            })
        }
        StmtKind::Assign { lhs, rhs } | StmtKind::AssignOp { lhs, rhs, .. } => {
            expression_has_primitive_result_taint(
                lhs,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            ) || expression_has_primitive_result_taint(
                rhs,
                error_nodes,
                unknown_self_fields,
                local_paths,
                tainted_bindings,
            )
        }
    }) || block.tail.is_some_and(|tail| {
        expression_has_primitive_result_taint(
            tail,
            error_nodes,
            unknown_self_fields,
            local_paths,
            tainted_bindings,
        )
    })
}

/// The expression a block initializer contributes for provenance: a value
/// block `{ ...; tail }` behaves as its tail for literal-local, pair, and
/// alias tracking, so `let x = { 1 }` and `let x = { let y = 1\n  y }`
/// register the same way `let x = 1` and `let x = y` do.
fn initializer_provenance<'hir>(init: &'hir Expr<'hir>) -> &'hir Expr<'hir> {
    let mut expr = init;
    while let ExprKind::Block(block) = expr.kind {
        let Some(tail) = block.tail else {
            break;
        };
        expr = tail;
    }
    expr
}

fn can_track_unannotated_float_literal_alias(
    source_has_float_literal_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_float_literal_provenance && initializer_is_plain_path && !alias_has_annotation
}

fn can_track_unannotated_integer_literal_alias(
    source_has_integer_literal_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_literal_provenance && initializer_is_plain_path && !alias_has_annotation
}

fn can_track_resolved_computed_literal_alias(
    source_has_resolved_computed_literal_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_resolved_computed_literal_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

fn can_track_unannotated_integer_bitwise_pair_alias(
    source_has_integer_bitwise_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_bitwise_pair_provenance && initializer_is_plain_path && !alias_has_annotation
}

fn can_track_unannotated_integer_addition_pair_alias(
    source_has_integer_addition_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_addition_pair_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

fn can_track_unannotated_integer_wrapping_pair_alias(
    source_has_integer_wrapping_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_wrapping_pair_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

fn can_track_unannotated_integer_subtraction_pair_alias(
    source_has_integer_subtraction_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_subtraction_pair_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

fn can_track_unannotated_integer_multiplication_pair_alias(
    source_has_integer_multiplication_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_multiplication_pair_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

fn can_track_unannotated_integer_division_pair_alias(
    source_has_integer_division_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_division_pair_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

fn can_track_unannotated_integer_remainder_pair_alias(
    source_has_integer_remainder_pair_provenance: bool,
    initializer_is_plain_path: bool,
    alias_has_annotation: bool,
) -> bool {
    source_has_integer_remainder_pair_provenance
        && initializer_is_plain_path
        && !alias_has_annotation
}

/// `Some(is_empty)` when both literal bounds are comparable same-kind
/// literals; `None` leaves non-comparable bound pairs to the per-literal
/// type checks that already ran.
pub fn literal_range_is_empty<'hir>(
    start: &Option<PatRangeEnd<'hir>>,
    end: &Option<PatRangeEnd<'hir>>,
    inclusive: bool,
) -> Option<bool> {
    let (Some(start_bound), Some(end_bound)) = (start, end) else {
        return None;
    };
    let (
        PatRangeEnd::Lit(Lit::Int {
            value: Some(start_value),
            negated: start_negated,
        }),
        PatRangeEnd::Lit(Lit::Int {
            value: Some(end_value),
            negated: end_negated,
        }),
    ) = (start_bound, end_bound)
    else {
        let (PatRangeEnd::Lit(start_literal), PatRangeEnd::Lit(end_literal)) =
            (start_bound, end_bound)
        else {
            return None;
        };
        let (start_value, end_value) = match (start_literal, end_literal) {
            (Lit::Char(start_value), Lit::Char(end_value)) => {
                (*start_value as u128, *end_value as u128)
            }
            (Lit::Byte(start_value), Lit::Byte(end_value)) => {
                (*start_value as u128, *end_value as u128)
            }
            _ => return None,
        };
        return Some(if inclusive {
            start_value > end_value
        } else {
            start_value >= end_value
        });
    };
    // Compare sign-aware without materializing an `i128`: a negated bound
    // sorts before any non-negated bound, and among negated bounds the
    // larger magnitude is the smaller value. A `u128` magnitude can exceed
    // `i128::MAX` (`-2^127`), so `-(value as i128)` would overflow. `-0`
    // equals `0`, so a zero magnitude is never treated as negated.
    let start_negated = *start_negated && *start_value != 0;
    let end_negated = *end_negated && *end_value != 0;
    let ordering = match (start_negated, end_negated) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) => end_value.cmp(start_value),
        (false, false) => start_value.cmp(end_value),
    };
    Some(if inclusive {
        ordering == std::cmp::Ordering::Greater
    } else {
        ordering != std::cmp::Ordering::Less
    })
}

fn primitive_comparison_result(
    operator: BinOp,
    left: PrimTy,
    right: PrimTy,
) -> PrimitiveComparisonResult {
    if !matches!(
        operator,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    ) || !supports_primitive_literal(left)
        || !supports_primitive_literal(right)
    {
        return PrimitiveComparisonResult::Unsupported;
    }
    if left != right {
        return PrimitiveComparisonResult::TypeMismatch {
            expected: left,
            found: right,
        };
    }
    PrimitiveComparisonResult::Bool
}

fn primitive_arithmetic_result(
    operator: BinOp,
    left: PrimTy,
    right: PrimTy,
) -> PrimitiveArithmeticResult {
    if !matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div)
        || !is_arithmetic_primitive(left)
        || !is_arithmetic_primitive(right)
    {
        return PrimitiveArithmeticResult::Unsupported;
    }
    if left == right {
        PrimitiveArithmeticResult::Type(left)
    } else {
        PrimitiveArithmeticResult::TypeMismatch {
            expected: left,
            found: right,
        }
    }
}

fn primitive_wrapping_literal_left_result(
    operator: BinOp,
    literal: PrimitiveLiteralKind,
    right: PrimTy,
) -> PrimitiveArithmeticResult {
    if !matches!(operator, BinOp::WrapAdd | BinOp::WrapSub | BinOp::WrapMul)
        || literal != PrimitiveLiteralKind::Integer
        || !supports_primitive_literal(right)
    {
        return PrimitiveArithmeticResult::Unsupported;
    }

    if is_integer_primitive(right) {
        PrimitiveArithmeticResult::Type(right)
    } else {
        PrimitiveArithmeticResult::TypeMismatch {
            expected: PrimTy::I64,
            found: right,
        }
    }
}

fn primitive_bitwise_literal_left_result(
    operator: BinOp,
    right: PrimTy,
) -> PrimitiveArithmeticResult {
    if !matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
        || !supports_primitive_literal(right)
    {
        return PrimitiveArithmeticResult::Unsupported;
    }

    if is_integer_primitive(right) {
        PrimitiveArithmeticResult::Type(right)
    } else {
        PrimitiveArithmeticResult::TypeMismatch {
            expected: PrimTy::I64,
            found: right,
        }
    }
}

fn primitive_bitwise_integer_literal_pair_supported(
    operator: BinOp,
    right: PrimitiveLiteralKind,
) -> bool {
    matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
        && right == PrimitiveLiteralKind::Integer
}

fn primitive_bitwise_bool_literal_pair_supported(
    operator: BinOp,
    right: PrimitiveLiteralKind,
) -> bool {
    matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
        && right == PrimitiveLiteralKind::Bool
}

fn primitive_bitwise_char_literal_pair_supported(
    operator: BinOp,
    right: PrimitiveLiteralKind,
) -> bool {
    matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
        && matches!(
            right,
            PrimitiveLiteralKind::Character
                | PrimitiveLiteralKind::Bool
                | PrimitiveLiteralKind::Byte
                | PrimitiveLiteralKind::Integer
                | PrimitiveLiteralKind::FloatingPoint
        )
}

fn primitive_bitwise_byte_literal_left_result(
    operator: BinOp,
    right: PrimTy,
) -> PrimitiveArithmeticResult {
    if !matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor)
        || !supports_primitive_literal(right)
    {
        return PrimitiveArithmeticResult::Unsupported;
    }

    if right == PrimTy::Byte {
        PrimitiveArithmeticResult::Type(PrimTy::Byte)
    } else {
        PrimitiveArithmeticResult::TypeMismatch {
            expected: PrimTy::Byte,
            found: right,
        }
    }
}

fn primitive_bitwise_byte_literal_pair_result(
    operator: BinOp,
    right: PrimitiveLiteralKind,
) -> PrimitiveArithmeticResult {
    if right != PrimitiveLiteralKind::Byte {
        return PrimitiveArithmeticResult::Unsupported;
    }

    primitive_bitwise_byte_literal_left_result(operator, PrimTy::Byte)
}

fn primitive_bitwise_char_float_literal_rhs_type(operator: BinOp) -> Option<PrimTy> {
    matches!(operator, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor).then_some(PrimTy::F64)
}

fn can_defer_char_literal_path_trait(
    kind: PrimitiveLiteralKind,
    has_additional_site: bool,
    is_eligible_unannotated_numeric_literal_path: bool,
    is_eligible_unannotated_integer_literal_pair_path: bool,
) -> bool {
    match (kind, has_additional_site) {
        (PrimitiveLiteralKind::Integer, true) => is_eligible_unannotated_integer_literal_pair_path,
        (PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint, false) => {
            is_eligible_unannotated_numeric_literal_path
        }
        _ => false,
    }
}

const fn is_bitwise_primitive(primitive: PrimTy) -> bool {
    is_integer_primitive(primitive) || matches!(primitive, PrimTy::Byte)
}

const fn is_neg_primitive(primitive: PrimTy) -> bool {
    matches!(
        primitive,
        PrimTy::I8
            | PrimTy::I16
            | PrimTy::I32
            | PrimTy::I64
            | PrimTy::ISize
            | PrimTy::F32
            | PrimTy::F64
    )
}

const fn is_arithmetic_primitive(primitive: PrimTy) -> bool {
    is_integer_primitive(primitive) || matches!(primitive, PrimTy::F32 | PrimTy::F64)
}

fn primitive_arithmetic_literal_expected_type(
    operator: BinOp,
    left: PrimTy,
    literal: PrimitiveLiteralKind,
) -> Option<PrimTy> {
    (matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div)
        && is_arithmetic_primitive(left)
        && matches!(
            literal,
            PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
        ))
    .then_some(left)
}

fn primitive_arithmetic_literal_left_result(
    operator: BinOp,
    literal: PrimitiveLiteralKind,
    right: PrimTy,
) -> PrimitiveArithmeticResult {
    if !matches!(operator, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div)
        || !is_arithmetic_primitive(right)
        || !matches!(
            literal,
            PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::FloatingPoint
        )
    {
        return PrimitiveArithmeticResult::Unsupported;
    }

    if literal_family_accepts(literal, right) {
        PrimitiveArithmeticResult::Type(right)
    } else {
        let expected = match literal {
            PrimitiveLiteralKind::Integer => PrimTy::I64,
            PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
            PrimitiveLiteralKind::Bool
            | PrimitiveLiteralKind::Byte
            | PrimitiveLiteralKind::Character => unreachable!(),
        };
        PrimitiveArithmeticResult::TypeMismatch {
            expected,
            found: right,
        }
    }
}

fn primitive_comparison_literal_expected_type(
    kind: PrimitiveLiteralKind,
    path_type: PrimTy,
    literal_is_left: bool,
) -> Result<PrimTy, PrimTy> {
    if !literal_is_left {
        return Ok(path_type);
    }

    let default_type = match kind {
        PrimitiveLiteralKind::Integer => PrimTy::I64,
        PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
        PrimitiveLiteralKind::Bool => PrimTy::Bool,
        PrimitiveLiteralKind::Byte => PrimTy::Byte,
        PrimitiveLiteralKind::Character => PrimTy::Char,
    };
    let family_accepts = match kind {
        PrimitiveLiteralKind::Integer => is_integer_primitive(path_type),
        PrimitiveLiteralKind::FloatingPoint => matches!(path_type, PrimTy::F32 | PrimTy::F64),
        PrimitiveLiteralKind::Bool => path_type == PrimTy::Bool,
        PrimitiveLiteralKind::Byte => path_type == PrimTy::Byte,
        PrimitiveLiteralKind::Character => path_type == PrimTy::Char,
    };
    if family_accepts {
        Ok(path_type)
    } else {
        Err(default_type)
    }
}

fn primitive_bool_operand_result(found: PrimTy) -> PrimitiveBoolOperandResult {
    if found == PrimTy::Bool {
        PrimitiveBoolOperandResult::Bool
    } else if supports_primitive_literal(found) {
        PrimitiveBoolOperandResult::TypeMismatch { found }
    } else {
        PrimitiveBoolOperandResult::Unsupported
    }
}

/// The family default `β` resolves to when no site fixes it — used to
/// name `β` in a `v ⇐ β` mismatch diagnostic.
fn literal_variable_default_type(kind: PrimitiveLiteralKind) -> PrimTy {
    match kind {
        PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
        // Only integer and floating-point literals become variables.
        _ => PrimTy::I64,
    }
}

/// The literal family a concrete primitive belongs to, for `found` in a
/// `v ⇐ β` mismatch diagnostic.
fn concrete_literal_family(primitive: PrimTy) -> PrimitiveLiteralKind {
    match primitive {
        PrimTy::Bool => PrimitiveLiteralKind::Bool,
        PrimTy::Byte => PrimitiveLiteralKind::Byte,
        PrimTy::Char => PrimitiveLiteralKind::Character,
        PrimTy::F32 | PrimTy::F64 => PrimitiveLiteralKind::FloatingPoint,
        _ => PrimitiveLiteralKind::Integer,
    }
}

fn literal_family_accepts(kind: PrimitiveLiteralKind, expected: PrimTy) -> bool {
    match kind {
        PrimitiveLiteralKind::Integer => is_integer_primitive(expected),
        PrimitiveLiteralKind::FloatingPoint => matches!(expected, PrimTy::F32 | PrimTy::F64),
        PrimitiveLiteralKind::Bool
        | PrimitiveLiteralKind::Byte
        | PrimitiveLiteralKind::Character => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PrimitiveArithmeticResult, PrimitiveBoolOperandResult, PrimitiveComparisonResult,
        PrimitiveLiteralKind, can_defer_char_literal_path_trait,
        can_track_resolved_computed_literal_alias, can_track_unannotated_float_literal_alias,
        can_track_unannotated_integer_addition_pair_alias,
        can_track_unannotated_integer_bitwise_pair_alias,
        can_track_unannotated_integer_division_pair_alias,
        can_track_unannotated_integer_literal_alias,
        can_track_unannotated_integer_multiplication_pair_alias,
        can_track_unannotated_integer_remainder_pair_alias,
        can_track_unannotated_integer_subtraction_pair_alias,
        can_track_unannotated_integer_wrapping_pair_alias,
        primitive_arithmetic_literal_expected_type, primitive_arithmetic_literal_left_result,
        primitive_arithmetic_result, primitive_bitwise_bool_literal_pair_supported,
        primitive_bitwise_byte_literal_left_result, primitive_bitwise_byte_literal_pair_result,
        primitive_bitwise_char_float_literal_rhs_type,
        primitive_bitwise_char_literal_pair_supported,
        primitive_bitwise_integer_literal_pair_supported, primitive_bool_operand_result,
        primitive_comparison_literal_expected_type, primitive_comparison_result,
        primitive_shift_left_literal_supported,
    };
    use sai_hir::expressions::BinOp;
    use sai_resolve::prelude::PrimTy;

    const ARITHMETIC_OPERATORS: [BinOp; 4] = [BinOp::Add, BinOp::Sub, BinOp::Mul, BinOp::Div];

    const COMPARISON_OPERATORS: [BinOp; 6] = [
        BinOp::Eq,
        BinOp::Ne,
        BinOp::Lt,
        BinOp::Le,
        BinOp::Gt,
        BinOp::Ge,
    ];

    const SUPPORTED_PRIMITIVES: [PrimTy; 15] = [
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
    ];

    #[test]
    fn arithmetic_accepts_matching_integer_and_float_primitives_only() {
        let arithmetic_primitives = [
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
        ];
        for operator in ARITHMETIC_OPERATORS {
            for primitive in arithmetic_primitives {
                assert_eq!(
                    primitive_arithmetic_result(operator, primitive, primitive),
                    PrimitiveArithmeticResult::Type(primitive),
                    "{operator:?} on {primitive:?}"
                );
            }
            for (left, right) in [(PrimTy::I32, PrimTy::U32), (PrimTy::F32, PrimTy::F64)] {
                assert_eq!(
                    primitive_arithmetic_result(operator, left, right),
                    PrimitiveArithmeticResult::TypeMismatch {
                        expected: left,
                        found: right,
                    },
                    "{operator:?} on {left:?} and {right:?}"
                );
            }
            for primitive in [PrimTy::Bool, PrimTy::Byte, PrimTy::Char, PrimTy::Never] {
                assert_eq!(
                    primitive_arithmetic_result(operator, primitive, primitive),
                    PrimitiveArithmeticResult::Unsupported,
                    "{operator:?} on {primitive:?}"
                );
            }
            assert_eq!(
                primitive_arithmetic_result(operator, PrimTy::I32, PrimTy::Byte),
                PrimitiveArithmeticResult::Unsupported
            );
        }
        for unsupported in [BinOp::Rem, BinOp::And, BinOp::Eq] {
            assert_eq!(
                primitive_arithmetic_result(unsupported, PrimTy::I32, PrimTy::I32),
                PrimitiveArithmeticResult::Unsupported,
                "{unsupported:?}"
            );
        }
    }

    #[test]
    fn arithmetic_accepts_only_numeric_literals_against_concrete_numeric_left_types() {
        let arithmetic_primitives = [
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
        ];
        for operator in ARITHMETIC_OPERATORS {
            for primitive in arithmetic_primitives {
                assert_eq!(
                    primitive_arithmetic_literal_expected_type(
                        operator,
                        primitive,
                        PrimitiveLiteralKind::Integer
                    ),
                    Some(primitive),
                    "integer literal on the right of {primitive:?} {operator:?}"
                );
                assert_eq!(
                    primitive_arithmetic_literal_expected_type(
                        operator,
                        primitive,
                        PrimitiveLiteralKind::FloatingPoint
                    ),
                    Some(primitive),
                    "float literal on the right of {primitive:?} {operator:?}"
                );
                for literal in [
                    PrimitiveLiteralKind::Bool,
                    PrimitiveLiteralKind::Byte,
                    PrimitiveLiteralKind::Character,
                ] {
                    assert_eq!(
                        primitive_arithmetic_literal_expected_type(operator, primitive, literal),
                        None,
                        "{literal:?} on the right of {primitive:?} {operator:?}"
                    );
                }
            }
            for primitive in [PrimTy::Bool, PrimTy::Byte, PrimTy::Char, PrimTy::Never] {
                assert_eq!(
                    primitive_arithmetic_literal_expected_type(
                        operator,
                        primitive,
                        PrimitiveLiteralKind::Integer
                    ),
                    None,
                    "non-numeric {primitive:?} left type for {operator:?}"
                );
            }
        }
        for operator in [BinOp::Rem, BinOp::And, BinOp::Eq] {
            assert_eq!(
                primitive_arithmetic_literal_expected_type(
                    operator,
                    PrimTy::I32,
                    PrimitiveLiteralKind::Integer
                ),
                None,
                "numeric literals remain gated for {operator:?}"
            );
        }
    }

    #[test]
    fn arithmetic_left_literals_unify_with_concrete_paths_by_family() {
        let integer_types = [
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
        ];
        for operator in ARITHMETIC_OPERATORS {
            for primitive in integer_types {
                assert_eq!(
                    primitive_arithmetic_literal_left_result(
                        operator,
                        PrimitiveLiteralKind::Integer,
                        primitive
                    ),
                    PrimitiveArithmeticResult::Type(primitive),
                    "integer literal on the left of {primitive:?} {operator:?}"
                );
            }
            for primitive in [PrimTy::F32, PrimTy::F64] {
                assert_eq!(
                    primitive_arithmetic_literal_left_result(
                        operator,
                        PrimitiveLiteralKind::FloatingPoint,
                        primitive
                    ),
                    PrimitiveArithmeticResult::Type(primitive),
                    "float literal on the left of {primitive:?} {operator:?}"
                );
            }
            assert_eq!(
                primitive_arithmetic_literal_left_result(
                    operator,
                    PrimitiveLiteralKind::Integer,
                    PrimTy::F32
                ),
                PrimitiveArithmeticResult::TypeMismatch {
                    expected: PrimTy::I64,
                    found: PrimTy::F32,
                }
            );
            assert_eq!(
                primitive_arithmetic_literal_left_result(
                    operator,
                    PrimitiveLiteralKind::FloatingPoint,
                    PrimTy::U8
                ),
                PrimitiveArithmeticResult::TypeMismatch {
                    expected: PrimTy::F64,
                    found: PrimTy::U8,
                }
            );
            for literal in [
                PrimitiveLiteralKind::Bool,
                PrimitiveLiteralKind::Byte,
                PrimitiveLiteralKind::Character,
            ] {
                assert_eq!(
                    primitive_arithmetic_literal_left_result(operator, literal, PrimTy::I32),
                    PrimitiveArithmeticResult::Unsupported,
                    "{literal:?} literal on the left of {operator:?}"
                );
            }
            for primitive in [PrimTy::Bool, PrimTy::Byte, PrimTy::Char, PrimTy::Never] {
                assert_eq!(
                    primitive_arithmetic_literal_left_result(
                        operator,
                        PrimitiveLiteralKind::Integer,
                        primitive
                    ),
                    PrimitiveArithmeticResult::Unsupported,
                    "non-numeric {primitive:?} path on the right of {operator:?}"
                );
            }
        }
        for operator in [BinOp::Rem, BinOp::And, BinOp::Eq] {
            assert_eq!(
                primitive_arithmetic_literal_left_result(
                    operator,
                    PrimitiveLiteralKind::Integer,
                    PrimTy::I32
                ),
                PrimitiveArithmeticResult::Unsupported,
                "left literals remain gated for {operator:?}"
            );
        }
    }

    #[test]
    fn every_comparison_operator_accepts_each_supported_primitive_type() {
        for operator in COMPARISON_OPERATORS {
            for primitive in SUPPORTED_PRIMITIVES {
                assert_eq!(
                    primitive_comparison_result(operator, primitive, primitive),
                    PrimitiveComparisonResult::Bool,
                    "{operator:?} on {primitive:?}"
                );
            }
        }
    }

    #[test]
    fn primitive_comparison_rejects_mismatched_types_and_non_comparison_operators() {
        for operator in COMPARISON_OPERATORS {
            assert_eq!(
                primitive_comparison_result(operator, PrimTy::I32, PrimTy::U32),
                PrimitiveComparisonResult::TypeMismatch {
                    expected: PrimTy::I32,
                    found: PrimTy::U32,
                }
            );
        }
        assert_eq!(
            primitive_comparison_result(BinOp::Add, PrimTy::I32, PrimTy::I32),
            PrimitiveComparisonResult::Unsupported
        );
        assert_eq!(
            primitive_comparison_result(BinOp::Eq, PrimTy::Never, PrimTy::Never),
            PrimitiveComparisonResult::Unsupported
        );
    }

    #[test]
    fn comparison_literals_follow_operand_order_and_literal_family() {
        for (kind, matching_path, other_path) in [
            (super::PrimitiveLiteralKind::Bool, PrimTy::Bool, PrimTy::I32),
            (
                super::PrimitiveLiteralKind::Character,
                PrimTy::Char,
                PrimTy::I32,
            ),
            (super::PrimitiveLiteralKind::Byte, PrimTy::Byte, PrimTy::I32),
            (
                super::PrimitiveLiteralKind::Integer,
                PrimTy::I8,
                PrimTy::F32,
            ),
            (
                super::PrimitiveLiteralKind::FloatingPoint,
                PrimTy::F32,
                PrimTy::I8,
            ),
        ] {
            assert_eq!(
                primitive_comparison_literal_expected_type(kind, matching_path, true),
                Ok(matching_path),
                "{kind:?} literal on the left"
            );
            assert_eq!(
                primitive_comparison_literal_expected_type(kind, matching_path, false),
                Ok(matching_path),
                "{kind:?} literal on the right"
            );
            let expected_default = match kind {
                super::PrimitiveLiteralKind::Integer => PrimTy::I64,
                super::PrimitiveLiteralKind::FloatingPoint => PrimTy::F64,
                super::PrimitiveLiteralKind::Bool => PrimTy::Bool,
                super::PrimitiveLiteralKind::Byte => PrimTy::Byte,
                super::PrimitiveLiteralKind::Character => PrimTy::Char,
            };
            assert_eq!(
                primitive_comparison_literal_expected_type(kind, other_path, true),
                Err(expected_default),
                "{kind:?} literal on the left with incompatible path type"
            );
            assert_eq!(
                primitive_comparison_literal_expected_type(kind, other_path, false),
                Ok(other_path),
                "{kind:?} literal on the right is checked against the path"
            );
        }

        for integer_type in [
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
        ] {
            assert_eq!(
                primitive_comparison_literal_expected_type(
                    super::PrimitiveLiteralKind::Integer,
                    integer_type,
                    true,
                ),
                Ok(integer_type)
            );
        }
        assert_eq!(
            primitive_comparison_literal_expected_type(
                super::PrimitiveLiteralKind::FloatingPoint,
                PrimTy::F64,
                true,
            ),
            Ok(PrimTy::F64)
        );
    }

    #[test]
    fn logical_and_not_operands_require_bool_and_reject_unsupported_types() {
        assert_eq!(
            primitive_bool_operand_result(PrimTy::Bool),
            PrimitiveBoolOperandResult::Bool
        );
        for primitive in SUPPORTED_PRIMITIVES
            .into_iter()
            .filter(|ty| *ty != PrimTy::Bool)
        {
            assert_eq!(
                primitive_bool_operand_result(primitive),
                PrimitiveBoolOperandResult::TypeMismatch { found: primitive },
                "{primitive:?}"
            );
        }
        assert_eq!(
            primitive_bool_operand_result(PrimTy::Never),
            PrimitiveBoolOperandResult::Unsupported
        );
    }

    #[test]
    fn shift_left_accepts_only_integer_and_byte_literal_kinds() {
        for kind in [PrimitiveLiteralKind::Integer, PrimitiveLiteralKind::Byte] {
            assert!(
                primitive_shift_left_literal_supported(kind),
                "{kind:?} literals are supported on the left of a shift"
            );
        }
        for kind in [
            PrimitiveLiteralKind::FloatingPoint,
            PrimitiveLiteralKind::Bool,
            PrimitiveLiteralKind::Character,
        ] {
            assert!(
                !primitive_shift_left_literal_supported(kind),
                "{kind:?} literals remain unsupported on the left of a shift"
            );
        }
    }

    #[test]
    fn byte_literal_bitwise_left_requires_a_byte_path_for_each_bitwise_operator() {
        for operator in [BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor] {
            assert_eq!(
                primitive_bitwise_byte_literal_left_result(operator, PrimTy::Byte),
                PrimitiveArithmeticResult::Type(PrimTy::Byte),
                "{operator:?} accepts a Byte right path"
            );
            for right in SUPPORTED_PRIMITIVES
                .into_iter()
                .filter(|primitive| *primitive != PrimTy::Byte)
            {
                assert_eq!(
                    primitive_bitwise_byte_literal_left_result(operator, right),
                    PrimitiveArithmeticResult::TypeMismatch {
                        expected: PrimTy::Byte,
                        found: right,
                    },
                    "{operator:?} with a {right:?} right path"
                );
            }
        }

        assert_eq!(
            primitive_bitwise_byte_literal_left_result(BinOp::Add, PrimTy::Byte),
            PrimitiveArithmeticResult::Unsupported
        );
        assert_eq!(
            primitive_bitwise_byte_literal_left_result(BinOp::BitXor, PrimTy::Never),
            PrimitiveArithmeticResult::Unsupported
        );
    }

    #[test]
    fn byte_literal_bitwise_pairs_require_byte_literals_on_both_sides() {
        for operator in [BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor] {
            assert_eq!(
                primitive_bitwise_byte_literal_pair_result(operator, PrimitiveLiteralKind::Byte),
                PrimitiveArithmeticResult::Type(PrimTy::Byte),
                "{operator:?} accepts a direct Byte/Byte pair"
            );
            for right in [
                PrimitiveLiteralKind::Integer,
                PrimitiveLiteralKind::FloatingPoint,
                PrimitiveLiteralKind::Bool,
                PrimitiveLiteralKind::Character,
            ] {
                assert_eq!(
                    primitive_bitwise_byte_literal_pair_result(operator, right),
                    PrimitiveArithmeticResult::Unsupported,
                    "{operator:?} keeps Byte/{right:?} literal pairs gated"
                );
            }
        }

        assert_eq!(
            primitive_bitwise_byte_literal_pair_result(BinOp::Add, PrimitiveLiteralKind::Byte),
            PrimitiveArithmeticResult::Unsupported
        );
    }

    #[test]
    fn integer_literal_bitwise_pairs_accept_only_integer_literals_for_bitwise_operators() {
        for operator in [BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor] {
            assert!(
                primitive_bitwise_integer_literal_pair_supported(
                    operator,
                    PrimitiveLiteralKind::Integer
                ),
                "{operator:?} accepts an integer/integer literal pair"
            );
            for right in [
                PrimitiveLiteralKind::FloatingPoint,
                PrimitiveLiteralKind::Bool,
                PrimitiveLiteralKind::Byte,
                PrimitiveLiteralKind::Character,
            ] {
                assert!(
                    !primitive_bitwise_integer_literal_pair_supported(operator, right),
                    "{operator:?} keeps integer/{right:?} literal pairs gated"
                );
            }
        }

        for operator in [BinOp::Add, BinOp::Shl, BinOp::Shr, BinOp::Eq] {
            assert!(
                !primitive_bitwise_integer_literal_pair_supported(
                    operator,
                    PrimitiveLiteralKind::Integer
                ),
                "{operator:?} integer literal pairs remain unsupported"
            );
        }
    }

    #[test]
    fn bool_literal_bitwise_pairs_accept_only_bool_literals_for_bitwise_operators() {
        for operator in [BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor] {
            assert!(
                primitive_bitwise_bool_literal_pair_supported(operator, PrimitiveLiteralKind::Bool),
                "{operator:?} accepts a Bool/Bool literal pair for diagnostics"
            );
            for right in [
                PrimitiveLiteralKind::Integer,
                PrimitiveLiteralKind::FloatingPoint,
                PrimitiveLiteralKind::Byte,
                PrimitiveLiteralKind::Character,
            ] {
                assert!(
                    !primitive_bitwise_bool_literal_pair_supported(operator, right),
                    "{operator:?} keeps Bool/{right:?} literal pairs gated"
                );
            }
        }

        for operator in [BinOp::Add, BinOp::Shl, BinOp::Shr, BinOp::Eq] {
            assert!(
                !primitive_bitwise_bool_literal_pair_supported(
                    operator,
                    PrimitiveLiteralKind::Bool
                ),
                "{operator:?} Bool literal pairs remain unsupported"
            );
        }
    }

    #[test]
    fn char_literal_bitwise_pairs_accept_all_direct_scalar_literals_for_bitwise_operators() {
        for operator in [BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor] {
            assert!(
                primitive_bitwise_char_literal_pair_supported(
                    operator,
                    PrimitiveLiteralKind::Character
                ),
                "{operator:?} accepts a Char/Char literal pair for trait diagnostics"
            );
            assert!(
                primitive_bitwise_char_literal_pair_supported(operator, PrimitiveLiteralKind::Bool),
                "{operator:?} accepts a Char/Bool literal pair for trait diagnostics"
            );
            assert!(
                primitive_bitwise_char_literal_pair_supported(operator, PrimitiveLiteralKind::Byte),
                "{operator:?} accepts a Char/Byte literal pair for trait diagnostics"
            );
            assert!(
                primitive_bitwise_char_literal_pair_supported(
                    operator,
                    PrimitiveLiteralKind::Integer
                ),
                "{operator:?} accepts a Char/integer literal pair for trait diagnostics"
            );
            assert!(
                primitive_bitwise_char_literal_pair_supported(
                    operator,
                    PrimitiveLiteralKind::FloatingPoint
                ),
                "{operator:?} accepts a Char/float literal pair for trait diagnostics"
            );
        }

        for operator in [BinOp::Add, BinOp::Shl, BinOp::Shr, BinOp::Eq] {
            for right in [
                PrimitiveLiteralKind::Character,
                PrimitiveLiteralKind::Bool,
                PrimitiveLiteralKind::Byte,
                PrimitiveLiteralKind::Integer,
                PrimitiveLiteralKind::FloatingPoint,
            ] {
                assert!(
                    !primitive_bitwise_char_literal_pair_supported(operator, right),
                    "{operator:?} Char/{right:?} literal pairs remain unsupported"
                );
            }
        }
    }

    #[test]
    fn char_bitwise_float_literal_rhs_defaults_to_f64_for_each_operator() {
        for operator in [BinOp::BitAnd, BinOp::BitOr, BinOp::BitXor] {
            assert_eq!(
                primitive_bitwise_char_float_literal_rhs_type(operator),
                Some(PrimTy::F64),
                "{operator:?} leaves a Char-right float literal unconstrained"
            );
        }
        assert_eq!(
            primitive_bitwise_char_float_literal_rhs_type(BinOp::Add),
            None
        );
    }

    #[test]
    fn char_path_trait_deferral_requires_eligible_literal_provenance() {
        assert!(can_defer_char_literal_path_trait(
            PrimitiveLiteralKind::Integer,
            false,
            true,
            false
        ));
        assert!(can_defer_char_literal_path_trait(
            PrimitiveLiteralKind::FloatingPoint,
            false,
            true,
            false
        ));
        for kind in [
            PrimitiveLiteralKind::Bool,
            PrimitiveLiteralKind::Byte,
            PrimitiveLiteralKind::Character,
        ] {
            assert!(
                !can_defer_char_literal_path_trait(kind, false, true, false),
                "{kind:?} literal locals remain gated"
            );
        }
        assert!(
            !can_defer_char_literal_path_trait(PrimitiveLiteralKind::Integer, false, false, false),
            "a path without direct-literal provenance remains ineligible"
        );
        assert!(
            can_defer_char_literal_path_trait(PrimitiveLiteralKind::Integer, true, false, true),
            "a direct integer-literal bitwise pair may defer with its additional source site"
        );
        assert!(
            !can_defer_char_literal_path_trait(PrimitiveLiteralKind::Integer, true, true, false),
            "other computed integer literal variables with another source site remain gated"
        );
        assert!(
            !can_defer_char_literal_path_trait(
                PrimitiveLiteralKind::FloatingPoint,
                true,
                true,
                true
            ),
            "float literal variables with another source site remain gated"
        );
    }

    #[test]
    fn float_literal_alias_tracking_propagates_only_unannotated_plain_paths() {
        assert!(
            can_track_unannotated_float_literal_alias(true, true, false),
            "a direct literal or already tracked alias can source provenance"
        );
        assert!(
            !can_track_unannotated_float_literal_alias(true, true, true),
            "an annotated concrete copy follows the existing concrete-path route"
        );
        assert!(
            !can_track_unannotated_float_literal_alias(false, true, false),
            "a source without literal provenance cannot start an alias chain"
        );
        assert!(
            !can_track_unannotated_float_literal_alias(true, false, false),
            "computed initializers do not propagate literal provenance"
        );
    }

    #[test]
    fn integer_literal_alias_tracking_propagates_only_unannotated_plain_paths() {
        assert!(
            can_track_unannotated_integer_literal_alias(true, true, false),
            "a direct integer literal or tracked alias can source provenance"
        );
        assert!(
            !can_track_unannotated_integer_literal_alias(true, true, true),
            "an annotated concrete copy is not tracked as an inferred alias"
        );
        assert!(
            !can_track_unannotated_integer_literal_alias(false, true, false),
            "computed literals and other sources without provenance cannot start a chain"
        );
        assert!(
            !can_track_unannotated_integer_literal_alias(true, false, false),
            "computed initializers do not propagate integer-literal provenance"
        );
    }

    #[test]
    fn resolved_computed_literal_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_resolved_computed_literal_alias(true, true, false),
            "an eligible resolved computation can source unannotated path copies"
        );
        assert!(
            !can_track_resolved_computed_literal_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_resolved_computed_literal_alias(false, true, false),
            "other resolved literal variables do not gain computed provenance"
        );
        assert!(
            !can_track_resolved_computed_literal_alias(true, false, false),
            "computed expressions do not propagate path-alias provenance"
        );
    }

    #[test]
    fn integer_bitwise_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_bitwise_pair_alias(true, true, false),
            "a direct integer-literal bitwise pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_bitwise_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_bitwise_pair_alias(false, true, false),
            "other computed expressions do not gain bitwise-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_bitwise_pair_alias(true, false, false),
            "computed initializers do not propagate bitwise-pair provenance"
        );
    }

    #[test]
    fn integer_addition_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_addition_pair_alias(true, true, false),
            "a direct integer-literal addition pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_addition_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_addition_pair_alias(false, true, false),
            "other computed expressions do not gain addition-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_addition_pair_alias(true, false, false),
            "computed initializers do not propagate addition-pair provenance"
        );
    }

    #[test]
    fn integer_wrapping_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_wrapping_pair_alias(true, true, false),
            "a direct integer-literal wrapping pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_wrapping_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_wrapping_pair_alias(false, true, false),
            "other computed expressions do not gain wrapping-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_wrapping_pair_alias(true, false, false),
            "computed initializers do not propagate wrapping-pair provenance"
        );
    }

    #[test]
    fn integer_subtraction_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_subtraction_pair_alias(true, true, false),
            "a direct integer-literal subtraction pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_subtraction_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_subtraction_pair_alias(false, true, false),
            "other computed expressions do not gain subtraction-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_subtraction_pair_alias(true, false, false),
            "computed initializers do not propagate subtraction-pair provenance"
        );
    }

    #[test]
    fn integer_multiplication_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_multiplication_pair_alias(true, true, false),
            "a direct integer-literal multiplication pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_multiplication_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_multiplication_pair_alias(false, true, false),
            "other computed expressions do not gain multiplication-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_multiplication_pair_alias(true, false, false),
            "computed initializers do not propagate multiplication-pair provenance"
        );
    }

    #[test]
    fn integer_division_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_division_pair_alias(true, true, false),
            "a direct integer-literal division pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_division_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_division_pair_alias(false, true, false),
            "other computed expressions do not gain division-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_division_pair_alias(true, false, false),
            "computed initializers do not propagate division-pair provenance"
        );
    }

    #[test]
    fn integer_remainder_pair_alias_tracking_requires_provenance_and_plain_paths() {
        assert!(
            can_track_unannotated_integer_remainder_pair_alias(true, true, false),
            "a direct integer-literal remainder pair can source unannotated copies"
        );
        assert!(
            !can_track_unannotated_integer_remainder_pair_alias(true, true, true),
            "annotated copies use the existing concrete-path behavior"
        );
        assert!(
            !can_track_unannotated_integer_remainder_pair_alias(false, true, false),
            "other computed expressions do not gain remainder-pair provenance"
        );
        assert!(
            !can_track_unannotated_integer_remainder_pair_alias(true, false, false),
            "computed initializers do not propagate remainder-pair provenance"
        );
    }
}

fn primitive_literal_kind(literal: Lit<'_>) -> Option<PrimitiveLiteralKind> {
    match literal {
        Lit::Int { .. } => Some(PrimitiveLiteralKind::Integer),
        Lit::Float { .. } => Some(PrimitiveLiteralKind::FloatingPoint),
        Lit::Bool(_) => Some(PrimitiveLiteralKind::Bool),
        Lit::Byte(_) => Some(PrimitiveLiteralKind::Byte),
        Lit::Char(_) => Some(PrimitiveLiteralKind::Character),
        Lit::Str(_) | Lit::ByteStr(_) => None,
    }
}

/// Every literal family a `Str`-position mismatch can name — total, unlike
/// `primitive_literal_kind`, which excludes the `Str`/`Slice<Byte>` literals.
fn scalar_literal_kind(literal: Lit<'_>) -> ScalarLiteralKind {
    match literal {
        Lit::Int { .. } => ScalarLiteralKind::Primitive(PrimitiveLiteralKind::Integer),
        Lit::Float { .. } => ScalarLiteralKind::Primitive(PrimitiveLiteralKind::FloatingPoint),
        Lit::Bool(_) => ScalarLiteralKind::Primitive(PrimitiveLiteralKind::Bool),
        Lit::Byte(_) => ScalarLiteralKind::Primitive(PrimitiveLiteralKind::Byte),
        Lit::Char(_) => ScalarLiteralKind::Primitive(PrimitiveLiteralKind::Character),
        Lit::Str(_) => ScalarLiteralKind::Str,
        Lit::ByteStr(_) => ScalarLiteralKind::ByteStr,
    }
}

fn is_supported_direct_call_arithmetic_operands(
    left: &Expr<'_>,
    right: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
    call_signatures: Option<&HashMap<HirId, PrimitiveCallSignature>>,
) -> bool {
    let is_numeric_literal_or_path = |expression: &Expr<'_>| match expression.kind {
        ExprKind::Lit(Lit::Int { .. } | Lit::Float { .. }) | ExprKind::Path(_) => true,
        // Indexed and tuple-projection leaves type through the shared
        // operand probe exactly like they do in tail positions, so the
        // shape admission here is shape-only — what the probe cannot
        // type gates the body either way.
        ExprKind::Index(..) | ExprKind::TupleField { .. } => true,
        ExprKind::Field { .. } => is_direct_call_known_self_field(expression, fields),
        ExprKind::Call { base: None, .. } => {
            call_signatures.is_some_and(|signatures| signatures.contains_key(&expression.hir_id))
        }
        _ => false,
    };
    if !is_numeric_literal_or_path(left) || !is_numeric_literal_or_path(right) {
        return false;
    }

    // This call-argument slice can constrain same-kind numeric literal pairs;
    // mixed integer/float literal pairs remain outside its bounded inference.
    if matches!(left.kind, ExprKind::Lit(_)) && matches!(right.kind, ExprKind::Lit(_)) {
        return matches!(
            (left.kind, right.kind),
            (
                ExprKind::Lit(Lit::Int { .. }),
                ExprKind::Lit(Lit::Int { .. })
            ) | (
                ExprKind::Lit(Lit::Float { .. }),
                ExprKind::Lit(Lit::Float { .. })
            )
        );
    }
    true
}

fn is_supported_direct_call_remainder_operands(
    left: &Expr<'_>,
    right: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    // A projection leaf is path-like here exactly like the comparison
    // mirror: its element type is fixed by the container, so it both
    // constrains literal siblings and types through the shared operand
    // probe.
    let is_path_like = |expression: &Expr<'_>| {
        matches!(
            expression.kind,
            ExprKind::Path(_) | ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) || is_direct_call_known_self_field(expression, fields)
    };
    match (left.kind, right.kind) {
        _ if is_path_like(left) && is_path_like(right) => true,
        _ if is_path_like(left) && matches!(right.kind, ExprKind::Lit(Lit::Int { .. })) => true,
        _ if is_path_like(right) && matches!(left.kind, ExprKind::Lit(Lit::Int { .. })) => true,
        (ExprKind::Lit(Lit::Int { .. }), ExprKind::Lit(Lit::Int { .. })) => true,
        _ => false,
    }
}

fn is_supported_direct_call_comparison_operands(
    left: &Expr<'_>,
    right: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    // A projection leaf is path-like here: its element type is fixed
    // by the container, so it both constrains literal siblings and
    // types through the shared operand probe.
    let is_path_like = |expression: &Expr<'_>| {
        matches!(
            expression.kind,
            ExprKind::Path(_) | ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) || is_direct_call_known_self_field(expression, fields)
    };
    let is_primitive_literal_or_path = |expression: &Expr<'_>| match expression.kind {
        ExprKind::Lit(literal) => primitive_literal_kind(literal).is_some(),
        _ => is_path_like(expression),
    };
    if !is_primitive_literal_or_path(left) || !is_primitive_literal_or_path(right) {
        return false;
    }

    // The bounded comparison form needs a concrete local type to constrain a
    // possible literal. Literal/literal comparisons have no such witness.
    is_path_like(left) || is_path_like(right)
}

fn is_supported_direct_call_logical_operands(
    left: &Expr<'_>,
    right: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    let is_path_or_bool_literal = |operand: &Expr<'_>| {
        matches!(
            operand.kind,
            ExprKind::Path(_)
                | ExprKind::Lit(Lit::Bool(_))
                | ExprKind::Index(..)
                | ExprKind::TupleField { .. }
        ) || is_direct_call_known_self_field(operand, fields)
    };
    is_path_or_bool_literal(left) && is_path_or_bool_literal(right)
}

fn is_supported_direct_call_shift_operands(
    left: &Expr<'_>,
    right: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    // Projection leaves are path-like here exactly like the comparison
    // mirror: the element type is fixed by the container, so the
    // operand probe types them in either shift position.
    let is_path_like = |expression: &Expr<'_>| {
        matches!(
            expression.kind,
            ExprKind::Path(_) | ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) || is_direct_call_known_self_field(expression, fields)
    };
    match (left.kind, right.kind) {
        _ if is_path_like(left)
            && (is_path_like(right)
                || matches!(
                    right.kind,
                    ExprKind::Lit(Lit::Byte(_))
                        | ExprKind::Lit(
                            Lit::Int { .. } | Lit::Bool(_) | Lit::Char(_) | Lit::Float { .. }
                        )
                )) =>
        {
            true
        }
        (
            ExprKind::Lit(Lit::Byte(_)),
            ExprKind::Path(_)
            | ExprKind::Index(..)
            | ExprKind::TupleField { .. }
            | ExprKind::Lit(Lit::Byte(_))
            | ExprKind::Lit(Lit::Int { .. } | Lit::Bool(_) | Lit::Char(_) | Lit::Float { .. }),
        ) => true,
        (
            ExprKind::Lit(Lit::Int { .. }),
            ExprKind::Path(_)
            | ExprKind::Index(..)
            | ExprKind::TupleField { .. }
            | ExprKind::Lit(
                Lit::Int { .. } | Lit::Byte(_) | Lit::Bool(_) | Lit::Char(_) | Lit::Float { .. },
            ),
        ) => true,
        // A literal left operand also admits a known-field or
        // projection right operand — both desugar to a path leaf for
        // the shift-count slot.
        _ if matches!(left.kind, ExprKind::Lit(Lit::Byte(_) | Lit::Int { .. }))
            && (is_direct_call_known_self_field(right, fields)
                || matches!(
                    right.kind,
                    ExprKind::Index(..) | ExprKind::TupleField { .. }
                )) =>
        {
            true
        }
        _ => false,
    }
}

fn is_supported_direct_call_bitwise_operands(
    left: &Expr<'_>,
    right: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    // Projection leaves are path-like here exactly like the comparison
    // mirror: the element type is fixed by the container, so the
    // operand probe types them in either bitwise position.
    let is_path_like = |expression: &Expr<'_>| {
        matches!(
            expression.kind,
            ExprKind::Path(_) | ExprKind::Index(..) | ExprKind::TupleField { .. }
        ) || is_direct_call_known_self_field(expression, fields)
    };
    (is_path_like(left)
        && (is_path_like(right)
            || matches!(right.kind, ExprKind::Lit(Lit::Int { .. } | Lit::Byte(_)))))
        || (matches!(left.kind, ExprKind::Lit(Lit::Int { .. } | Lit::Byte(_)))
            && is_path_like(right))
        || matches!(
            (left.kind, right.kind),
            (
                ExprKind::Lit(Lit::Int { .. }),
                ExprKind::Lit(Lit::Int { .. })
            )
        )
        || matches!(
            (left.kind, right.kind),
            (ExprKind::Lit(Lit::Byte(_)), ExprKind::Lit(Lit::Byte(_)))
        )
        || matches!(
            (left.kind, right.kind),
            (ExprKind::Lit(Lit::Byte(_)), ExprKind::Lit(Lit::Int { .. }))
        )
        || matches!(
            (left.kind, right.kind),
            (
                ExprKind::Lit(Lit::Byte(_)),
                ExprKind::Lit(Lit::Bool(_) | Lit::Char(_) | Lit::Float { .. })
            )
        )
}

// A `self.f` leaf inside a call argument desugars to `let t = self.f`, so
// it is admissible wherever a path operand is — only known (projected)
// fields qualify; unknown fields keep the tainted boundary.
fn is_direct_call_known_self_field(
    expression: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    matches!(expression.kind, ExprKind::Field { .. })
        && fields.is_some_and(|fields| fields.contains_key(&expression.hir_id))
}

fn is_supported_direct_call_not_operand(
    operand: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    matches!(
        operand.kind,
        ExprKind::Path(_) | ExprKind::Lit(Lit::Bool(_))
    ) || is_direct_call_known_self_field(operand, fields)
}

fn is_supported_direct_call_bitwise_not_operand(
    operand: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    matches!(
        operand.kind,
        ExprKind::Path(_)
            | ExprKind::Lit(Lit::Int { .. } | Lit::Byte(_))
            | ExprKind::Index(..)
            | ExprKind::TupleField { .. }
    ) || is_direct_call_known_self_field(operand, fields)
}

fn is_supported_direct_call_neg_operand(
    operand: &Expr<'_>,
    fields: Option<&HashMap<HirId, PrimTy>>,
) -> bool {
    // Projection operands mirror the scan admission: the element type
    // is fixed by the container, so the unary fast path types it
    // through the operand probe.
    matches!(
        operand.kind,
        ExprKind::Path(_) | ExprKind::Index(..) | ExprKind::TupleField { .. }
    ) || is_direct_call_known_self_field(operand, fields)
}

fn primitive_shift_left_literal_supported(kind: PrimitiveLiteralKind) -> bool {
    matches!(
        kind,
        PrimitiveLiteralKind::Integer | PrimitiveLiteralKind::Byte
    )
}

/// Integer-domain exhaustiveness (§6.22.2): unguarded literal and range
/// patterns cover the scrutinee type's whole domain when the union of
/// their intervals spans every domain interval. Const-path patterns and
/// bounds are opaque to this pass and contribute nothing — a match that
/// needs them for coverage keeps the catch-all requirement. `USize` and
/// `ISize` domains are unbounded by design (the analysis must not depend
/// on pointer width, §6.22.2) and finite patterns can never cover them.

/// Whether a block's tail is a nested `if`/`match` — the shapes whose
/// branch types would need unification when the block is synthesized.
fn block_branches_on_value_tail(block: &Block<'_>) -> bool {
    let mut current = block;
    loop {
        let Some(tail) = current.tail else {
            return false;
        };
        match tail.kind {
            ExprKind::If { .. } | ExprKind::Match { .. } => return true,
            ExprKind::Block(inner) => current = inner,
            _ => return false,
        }
    }
}

pub fn integer_patterns_cover_domain(arms: &[Arm<'_>], scrutinee_type: PrimTy) -> bool {
    let Some(domain) = integer_domain_intervals(scrutinee_type) else {
        return false;
    };
    let mut covering = Vec::new();
    for arm in arms {
        if arm.guard.is_some() {
            continue;
        }
        collect_pattern_intervals(&arm.pat, &mut covering);
    }
    intervals_cover_domain(&domain, &mut covering)
}

fn integer_domain_intervals(scrutinee_type: PrimTy) -> Option<Vec<(i128, i128)>> {
    let interval = |lo: i128, hi: i128| Some(vec![(lo, hi)]);
    match scrutinee_type {
        PrimTy::I8 => interval(i8::MIN as i128, i8::MAX as i128),
        PrimTy::I16 => interval(i16::MIN as i128, i16::MAX as i128),
        PrimTy::I32 => interval(i32::MIN as i128, i32::MAX as i128),
        PrimTy::I64 => interval(i64::MIN as i128, i64::MAX as i128),
        PrimTy::U8 => interval(u8::MIN as i128, u8::MAX as i128),
        PrimTy::U16 => interval(u16::MIN as i128, u16::MAX as i128),
        PrimTy::U32 => interval(u32::MIN as i128, u32::MAX as i128),
        PrimTy::U64 => interval(u64::MIN as i128, u64::MAX as i128),
        PrimTy::Byte => interval(0, 255),
        PrimTy::Char => Some(vec![(0, 0xD7FF), (0xE000, 0x10FFFF)]),
        _ => None,
    }
}

/// Collects the inclusive integer intervals a pattern covers, in no
/// particular order. Open range ends use the `i128` extremes as sentinels;
/// the coverage sweep only tests them against the scrutinee domain, so the
/// sentinels never need arithmetic. Anything opaque (const paths, compound
/// patterns, bindings) contributes nothing.
fn collect_pattern_intervals(pattern: &Pat<'_>, covering: &mut Vec<(i128, i128)>) {
    match pattern.kind {
        // `x @ P` covers what `P` covers — the binding itself narrows nothing.
        PatKind::Binding { sub: Some(sub), .. } => collect_pattern_intervals(sub, covering),
        PatKind::Lit(literal) => {
            if let Some(value) = integer_literal_value(literal) {
                covering.push((value, value));
            }
        }
        PatKind::Or(alternatives) => {
            for alternative in alternatives {
                collect_pattern_intervals(alternative, covering);
            }
        }
        PatKind::Range {
            start,
            end,
            inclusive,
        } => {
            let lo = match start {
                None => i128::MIN,
                Some(PatRangeEnd::Lit(literal)) => match integer_literal_value(literal) {
                    Some(value) => value,
                    None => return,
                },
                Some(PatRangeEnd::Path(_)) => return,
            };
            let hi = match end {
                None => i128::MAX,
                Some(PatRangeEnd::Lit(literal)) => match integer_literal_value(literal) {
                    // `a..b` excludes `b`; `a..=b` includes it. The
                    // subtraction cannot overflow: a `b` of `i128::MIN`
                    // would make the range empty, which covers nothing
                    // either way.
                    Some(value) if inclusive => value,
                    Some(value) => value - 1,
                    None => return,
                },
                Some(PatRangeEnd::Path(_)) => return,
            };
            if lo <= hi {
                covering.push((lo, hi));
            }
        }
        _ => {}
    }
}

/// Whether the expression provably never completes normally — a sound
/// under-approximation used by the block-tail analysis: anything unsure
/// answers `false` and keeps the conservative gate.
/// `_` or a binding without a narrowing sub-pattern — `x`, `x @ _`
/// match every value (spec 6.22).
fn pattern_is_catch_all(pat: &Pat<'_>) -> bool {
    match pat.kind {
        PatKind::Wild => true,
        PatKind::Binding { sub: None, .. } => true,
        PatKind::Binding { sub: Some(sub), .. } => matches!(sub.kind, PatKind::Wild),
        _ => false,
    }
}

fn expr_diverges(expr: &Expr<'_>) -> bool {
    match expr.kind {
        ExprKind::Return(_) | ExprKind::Break { .. } | ExprKind::Continue { .. } => true,
        ExprKind::Block(block) => block_diverges(block),
        ExprKind::If {
            then,
            els: Some(els),
            ..
        } => block_diverges(then) && expr_diverges(els),
        // A match diverges when it is certainly exhaustive — an unguarded
        // wildcard or binding arm — and every arm body diverges. Guarded
        // or partial matches fall through and answer `false`.
        ExprKind::Match { arms, .. } => {
            !arms.is_empty()
                && arms
                    .iter()
                    .any(|arm| arm.guard.is_none() && pattern_is_catch_all(arm.pat))
                && arms.iter().all(|arm| expr_diverges(arm.body))
        }
        // A bare `loop` diverges when nothing inside it breaks out. Any
        // `break` anywhere in the body — even one targeting an inner loop
        // — conservatively denies divergence, which only ever keeps the
        // gate; it never accepts a non-diverging body.
        ExprKind::Loop {
            body,
            source: LoopSource::Loop,
            ..
        } => {
            let mut has_break = false;
            visit_block_exprs(body, &mut |expr| {
                if matches!(expr.kind, ExprKind::Break { .. }) {
                    has_break = true;
                }
            });
            !has_break
        }
        _ => false,
    }
}

fn block_diverges(block: &Block<'_>) -> bool {
    block
        .stmts
        .iter()
        .any(|stmt| matches!(stmt.kind, StmtKind::Expr(expression) if expr_diverges(expression)))
        || block.tail.map(expr_diverges).unwrap_or(false)
}

fn integer_literal_value(literal: Lit<'_>) -> Option<i128> {
    match literal {
        Lit::Int {
            value: Some(value),
            negated,
        } => {
            let value = i128::try_from(value).ok()?;
            Some(if negated { -value } else { value })
        }
        Lit::Char(c) => Some(c as i128),
        Lit::Byte(b) => Some(b as i128),
        _ => None,
    }
}

/// `domain` is a sorted list of disjoint inclusive intervals. Returns
/// whether `covering`'s union spans every one of them. Domain highs are at
/// most `u64::MAX`/`0x10FFFF`, so `hi + 1` never overflows `i128` for an
/// in-domain `hi`; a covering `hi` beyond the domain high short-circuits.
fn intervals_cover_domain(domain: &[(i128, i128)], covering: &mut [(i128, i128)]) -> bool {
    covering.sort_unstable();
    for &(dlo, dhi) in domain {
        // `cursor` is the lowest not-yet-covered point of this interval.
        let mut cursor = dlo;
        let mut covered = false;
        for &(lo, hi) in covering.iter() {
            if hi < cursor {
                continue;
            }
            if lo > cursor {
                break;
            }
            if hi >= dhi {
                covered = true;
                break;
            }
            cursor = hi + 1;
        }
        if !covered {
            return false;
        }
    }
    true
}

/// Whole-tree expression walker mirroring the driver's — divergence
/// and control-flow scans must reach every nested position (let
/// initializers included) or they conclude wrongly.
fn visit_expr_tree<'hir>(
    expression: &sai_hir::expressions::Expr<'hir>,
    visit: &mut impl FnMut(&sai_hir::expressions::Expr<'hir>),
) {
    use sai_hir::expressions::FmtPiece;
    visit(expression);
    match expression.kind {
        ExprKind::Field { base, .. }
        | ExprKind::TupleField { base, .. }
        | ExprKind::Unary(_, base)
        | ExprKind::Borrow(_, base)
        | ExprKind::Try(base)
        | ExprKind::Await(base)
        | ExprKind::AsCast { operand: base, .. } => visit_expr_tree(base, visit),
        ExprKind::Index(base, index) => {
            visit_expr_tree(base, visit);
            visit_expr_tree(index, visit);
        }
        ExprKind::Binary(_, left, right) => {
            visit_expr_tree(left, visit);
            visit_expr_tree(right, visit);
        }
        ExprKind::Range { start, end, .. } => {
            for operand in [start, end].into_iter().flatten() {
                visit_expr_tree(operand, visit);
            }
        }
        ExprKind::Call {
            callee, args, base, ..
        } => {
            visit_expr_tree(callee, visit);
            for argument in args {
                visit_expr_tree(argument.expr, visit);
            }
            if let Some(base) = base {
                visit_expr_tree(base, visit);
            }
        }
        ExprKind::ContractOld { args, base } => {
            for argument in args {
                visit_expr_tree(argument.expr, visit);
            }
            if let Some(base) = base {
                visit_expr_tree(base, visit);
            }
        }
        ExprKind::Tuple(elements) | ExprKind::Array(elements) => {
            for element in elements {
                visit_expr_tree(element, visit);
            }
        }
        ExprKind::Block(block)
        | ExprKind::AsyncBlock { block, .. }
        | ExprKind::Region { block, .. } => visit_block_exprs(block, visit),
        ExprKind::If { cond, then, els } => {
            visit_expr_tree(cond, visit);
            visit_block_exprs(then, visit);
            if let Some(els) = els {
                visit_expr_tree(els, visit);
            }
        }
        ExprKind::Match {
            scrutinee, arms, ..
        } => {
            visit_expr_tree(scrutinee, visit);
            for arm in arms.iter() {
                if let Some(guard) = arm.guard {
                    visit_expr_tree(guard, visit);
                }
                visit_expr_tree(arm.body, visit);
            }
        }
        ExprKind::Loop { body, .. } => visit_block_exprs(body, visit),
        ExprKind::Closure(closure) => visit_block_exprs(closure.body, visit),
        ExprKind::Break { value, .. } | ExprKind::Return(value) => {
            if let Some(value) = value {
                visit_expr_tree(value, visit);
            }
        }
        ExprKind::FormatString(pieces) => {
            for piece in pieces.iter() {
                if let FmtPiece::Arg { expr, .. } = piece {
                    visit_expr_tree(expr, visit);
                }
            }
        }
        _ => {}
    }
}

fn visit_block_exprs<'hir>(
    block: &sai_hir::expressions::Block<'hir>,
    visit: &mut impl FnMut(&sai_hir::expressions::Expr<'hir>),
) {
    for statement in block.stmts {
        match statement.kind {
            StmtKind::Let { init, els, .. } => {
                visit_expr_tree(init, visit);
                if let Some(els) = els {
                    visit_block_exprs(els, visit);
                }
            }
            StmtKind::Assign { lhs, rhs } | StmtKind::AssignOp { lhs, rhs, .. } => {
                visit_expr_tree(lhs, visit);
                visit_expr_tree(rhs, visit);
            }
            StmtKind::Assert { cond, msg, .. } => {
                visit_expr_tree(cond, visit);
                if let Some(msg) = msg {
                    visit_expr_tree(msg, visit);
                }
            }
            StmtKind::Expr(expression) => visit_expr_tree(expression, visit),
        }
    }
    if let Some(tail) = block.tail {
        visit_expr_tree(tail, visit);
    }
}
