#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgDelimKind {
    Other,
    StructBody,
    EnumBody,
    FnParams,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgDeclContext {
    Expr,
    TypeDecl,
    GenericParams,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::store::ladybug::tests) enum CfgPendingDecl {
    None,
    StructOrUnion,
    Enum,
    FnParams,
    GenericHeader,
}

#[derive(Clone, Copy)]
pub(in crate::store::ladybug::tests) struct CfgDelimFrame {
    pub(in crate::store::ladybug::tests) kind: CfgDelimKind,
    pub(in crate::store::ladybug::tests) pending_decl: CfgPendingDecl,
    pub(in crate::store::ladybug::tests) in_where: bool,
    pub(in crate::store::ladybug::tests) header_angle_depth: usize,
    pub(in crate::store::ladybug::tests) enum_expect_variant_brace: bool,
    pub(in crate::store::ladybug::tests) enum_in_discriminant: bool,
}

impl CfgDelimFrame {
    pub(in crate::store::ladybug::tests) fn new(kind: CfgDelimKind) -> Self {
        Self {
            kind,
            pending_decl: CfgPendingDecl::None,
            in_where: false,
            header_angle_depth: 0,
            enum_expect_variant_brace: false,
            enum_in_discriminant: false,
        }
    }
}
