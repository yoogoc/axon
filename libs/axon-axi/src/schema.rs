//! Read-only schema tables emitted by the Rust generator. Inspecting these
//! tables requires neither a heap nor an IDL parser at startup.
use alloc::vec::Vec;

pub struct ProtocolSchema {
    pub package: &'static str,
    pub version: u16,
    pub protocol: &'static str,
    pub id: u64,
    pub docs: Option<&'static str>,
    pub imports: &'static [(&'static str, u16)],
    pub types: &'static [Type],
    /// Index is the u16 IPC method ordinal.
    pub methods: &'static [Method],
}

pub type Fields = &'static [(&'static str, &'static str)];
pub enum Type {
    Struct(&'static str, Fields),
    Enum(&'static str, &'static [(&'static str, Fields)]),
    Resource(&'static str, Option<&'static str>),
}

pub struct Method {
    pub name: &'static str,
    pub docs: Option<&'static str>,
    pub arguments: Fields,
    pub result: Option<&'static str>,
    pub annotations: &'static [Annotation],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Annotation {
    Effect(&'static str),
    Idempotent,
    RequiresApproval,
    Deprecated(&'static str),
    Since(u16),
    Cost { cpu: u32, io: u32 },
}

impl From<Annotation> for crate::Annotation {
    fn from(value: Annotation) -> Self {
        match value {
            Annotation::Effect(v) => Self::Effect(v.into()),
            Annotation::Idempotent => Self::Idempotent,
            Annotation::RequiresApproval => Self::RequiresApproval,
            Annotation::Deprecated(v) => Self::Deprecated(v.into()),
            Annotation::Since(v) => Self::Since(v),
            Annotation::Cost { cpu, io } => Self::Cost { cpu, io },
        }
    }
}

fn fields(data: Fields) -> Vec<crate::Field> {
    data.iter()
        .map(|&(name, ty)| crate::Field {
            name: name.into(),
            ty: ty.into(),
        })
        .collect()
}
impl ProtocolSchema {
    /// Materialize the same owned reflection data as Document::describe.
    pub fn describe(&self) -> crate::ProtocolSchema {
        use crate::TypeDecl;
        crate::ProtocolSchema {
            package: self.package.into(),
            version: self.version,
            protocol: self.protocol.into(),
            id: self.id,
            docs: self.docs.map(Into::into),
            imports: self
                .imports
                .iter()
                .map(|&(path, version)| crate::Import {
                    path: path.into(),
                    version,
                })
                .collect(),
            types: self
                .types
                .iter()
                .map(|decl| match *decl {
                    Type::Struct(name, data) => TypeDecl::Struct {
                        name: name.into(),
                        fields: fields(data),
                    },
                    Type::Enum(name, cases) => TypeDecl::Enum {
                        name: name.into(),
                        variants: cases
                            .iter()
                            .map(|&(name, data)| crate::Variant {
                                name: name.into(),
                                fields: fields(data),
                            })
                            .collect(),
                    },
                    Type::Resource(name, base) => TypeDecl::Resource {
                        name: name.into(),
                        base: base.map(Into::into),
                    },
                })
                .collect(),
            methods: self
                .methods
                .iter()
                .map(|m| crate::MethodSchema {
                    name: m.name.into(),
                    docs: m.docs.map(Into::into),
                    arguments: fields(m.arguments),
                    result: m.result.map(Into::into),
                    annotations: m.annotations.iter().copied().map(Into::into).collect(),
                })
                .collect(),
        }
    }
}
