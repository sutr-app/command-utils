use crate::util::env_reader::EnvReader;

/// Reads a config, which itself only holds the values, from environment variables.
pub trait ConfigLoader {
    /// The config, or a `Result` of it when a value that cannot be read must stop the start
    /// instead of being replaced by the default.
    type Loaded;

    fn load(env: &EnvReader) -> Self::Loaded;

    fn load_from_env() -> Self::Loaded {
        Self::load(&EnvReader::Process)
    }
}
