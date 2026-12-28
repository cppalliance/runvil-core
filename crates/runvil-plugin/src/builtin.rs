/// Identities the Plugin set reserves for the Harness.
#[derive(Clone, Copy, Debug)]
pub enum BuiltinPack {
    /// Reserved for subagent tools.
    Subagents,
    /// Marks a prompt that needs a person.
    User,
}

impl BuiltinPack {
    /// The Packs the Harness adds to every installation.
    pub const ALL: [Self; 2] = [Self::Subagents, Self::User];

    /// The fully qualified name that determines the reserved Pack id.
    #[must_use]
    pub const fn fqn(self) -> &'static str {
        match self {
            Self::Subagents => "runvil/subagents",
            Self::User => "runvil/user",
        }
    }
}
