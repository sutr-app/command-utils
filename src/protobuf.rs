pub mod resolve;

use anyhow::{Context, Result};
use itertools::Itertools;
use prost::Message;
use prost_reflect::{
    DescriptorPool, DeserializeOptions, DynamicMessage, Kind, MessageDescriptor, ReflectMessage,
    SerializeOptions,
};
use protox::file::{ChainFileResolver, File, FileResolver, GoogleFileResolver};
use serde_json::de::Deserializer;
use std::io::Cursor;

/// Name the proto source is compiled under; it shows in error messages.
const SOURCE_FILE_NAME: &str = "temp.proto";

/// Serves the single in-memory proto source under `SOURCE_FILE_NAME`.
struct InMemorySource(String);

impl FileResolver for InMemorySource {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        if name == SOURCE_FILE_NAME {
            File::from_source(name, &self.0)
        } else {
            Err(protox::Error::file_not_found(name))
        }
    }
}

pub trait ProtobufDescriptorLoader {
    /// Compiles a proto source in process, so no protoc is needed at runtime.
    /// The source must be self-contained: only the well-known types can be
    /// imported. Imported files come before the source in the pool, as with
    /// protoc --include_imports.
    fn build_protobuf_descriptor(proto_string: &str) -> Result<DescriptorPool> {
        let mut resolver = ChainFileResolver::new();
        resolver.add(InMemorySource(proto_string.to_string()));
        resolver.add(GoogleFileResolver::new());
        let mut compiler = protox::Compiler::with_file_resolver(resolver);
        // protox puts the file:line:column of an error only in its Debug form.
        compiler
            .open_file(SOURCE_FILE_NAME)
            .map_err(|e| anyhow::anyhow!("Failed to compile protos: {e:?}"))?;
        Ok(compiler.descriptor_pool())
    }
}

#[derive(Debug, Clone)]
pub struct ProtobufDescriptor {
    pool: DescriptorPool,
}

// Per protobuf spec, map entry message always has key=1 and value=2
const MAP_VALUE_FIELD_NUMBER: u32 = 2;

/// Well-known types whose JSON form is any JSON value, not their field
/// structure; their messages also refer to each other.
const DYNAMIC_JSON_TYPES: [&str; 3] = [
    "google.protobuf.Struct",
    "google.protobuf.Value",
    "google.protobuf.ListValue",
];

fn is_dynamic_json_type(descriptor: &MessageDescriptor) -> bool {
    DYNAMIC_JSON_TYPES.contains(&descriptor.full_name())
}

impl ProtobufDescriptorLoader for ProtobufDescriptor {}
impl ProtobufDescriptor {
    pub fn new(proto_string: &str) -> Result<Self> {
        let pool = ProtobufDescriptor::build_protobuf_descriptor(proto_string)?;
        Ok(ProtobufDescriptor { pool })
    }
    pub fn get_message_names(&self) -> Vec<String> {
        self.get_messages()
            .into_iter()
            .map(|message| message.full_name().to_string())
            .collect()
    }
    /// All messages, those of the source first and then the imported ones.
    /// Callers take the first message as the schema's primary type, while
    /// the pool itself lists imported files before the source.
    pub fn get_messages(&self) -> Vec<MessageDescriptor> {
        let (source, imported): (Vec<_>, Vec<_>) = self
            .pool
            .all_messages()
            .partition(|message| message.parent_file().name() == SOURCE_FILE_NAME);
        source.into_iter().chain(imported).collect()
    }
    pub fn get_message_by_name(&self, message_name: &str) -> Option<MessageDescriptor> {
        self.pool.get_message_by_name(message_name)
    }
    /// Deserialize JSON string into a DynamicMessage.
    ///
    /// When `normalize_enum` is true, enum string values are normalized to
    /// UPPER_SNAKE_CASE before deserialization (requires parsing JSON into an
    /// intermediate `serde_json::Value`, which uses more memory).
    /// When false, a streaming deserializer is used (memory-efficient for
    /// large payloads such as base64-encoded binary fields).
    pub fn get_message_from_json(
        descriptor: MessageDescriptor,
        json: &str,
        normalize_enum: bool,
    ) -> Result<DynamicMessage> {
        Self::deserialize_json_str(descriptor, json, normalize_enum)
    }
    pub fn get_message_by_name_from_json(
        &self,
        message_name: &str,
        json: &str,
        normalize_enum: bool,
    ) -> Result<DynamicMessage> {
        let message_descriptor = self
            .get_message_by_name(message_name)
            .ok_or(anyhow::anyhow!("message not found by name: {message_name}"))?;
        Self::get_message_from_json(message_descriptor, json, normalize_enum)
    }
    pub fn get_message_from_bytes(
        descriptor: MessageDescriptor,
        bytes: &[u8],
    ) -> Result<DynamicMessage> {
        let cursor = std::io::Cursor::new(bytes);
        let dynamic_message = DynamicMessage::decode(descriptor, cursor)?;
        Ok(dynamic_message)
    }
    pub fn get_message_by_name_from_bytes(
        &self,
        message_name: &str,
        bytes: &[u8],
    ) -> Result<DynamicMessage> {
        let message_descriptor = self
            .get_message_by_name(message_name)
            .ok_or(anyhow::anyhow!("message not found by name: {message_name}"))?;
        Self::get_message_from_bytes(message_descriptor, bytes)
    }
    /// Decode JSON string directly into a concrete Protobuf type.
    ///
    /// When `normalize_enum` is true, enum string values are normalized to
    /// UPPER_SNAKE_CASE before deserialization (requires intermediate
    /// `serde_json::Value` allocation).
    /// When false, a streaming deserializer is used (memory-efficient).
    pub fn decode_from_json<T: ReflectMessage + Default>(
        json: impl AsRef<str>,
        normalize_enum: bool,
    ) -> Result<T> {
        let descriptor = T::default().descriptor();
        let decoded = Self::deserialize_json_str(descriptor, json.as_ref(), normalize_enum)?;
        decoded.transcode_to::<T>().context(format!(
            "decode_from_json: on transcoding dynamic message to {}",
            std::any::type_name::<T>()
        ))
    }
    pub fn serialize_message<T: Message>(arg: &T) -> Vec<u8> {
        let mut buf = Vec::with_capacity(arg.encoded_len());
        arg.encode(&mut buf).unwrap();
        buf
    }
    pub fn deserialize_message<T: Message + Default>(buf: &[u8]) -> Result<T> {
        T::decode(&mut Cursor::new(buf)).map_err(|e| e.into())
    }
    pub fn message_to_json(message: &DynamicMessage) -> Result<String> {
        let json = serde_json::to_string(&message)?;
        Ok(json)
    }
    pub fn message_to_json_value(message: &DynamicMessage) -> Result<serde_json::Value> {
        let json = serde_json::to_value(message)?;
        Ok(json)
    }

    /// Convert DynamicMessage to JSON Value using original proto field names (snake_case)
    ///
    /// This is useful when the JSON needs to preserve the original field names
    /// instead of converting to lowerCamelCase (which is the default protobuf JSON mapping).
    pub fn message_to_json_value_with_proto_names(
        message: &DynamicMessage,
    ) -> Result<serde_json::Value> {
        let options = SerializeOptions::new().use_proto_field_name(true);
        let json = message.serialize_with_options(serde_json::value::Serializer, &options)?;
        Ok(json)
    }
    pub fn print_dynamic_message(message: &DynamicMessage, byte_to_string: bool) {
        let message_str = Self::dynamic_message_to_string(message, byte_to_string);
        println!("{message_str}");
    }
    pub fn dynamic_message_to_string(message: &DynamicMessage, byte_to_string: bool) -> String {
        message
            .fields()
            .map(|(field, value)| {
                format!(
                    "{}: {}\n",
                    field.name(),
                    Self::value_to_string(value, byte_to_string)
                )
            })
            .join("")
    }
    fn value_to_string(v: &prost_reflect::Value, byte_to_string: bool) -> String {
        match v {
            prost_reflect::Value::Bool(v) => format!("{v}"),
            prost_reflect::Value::I32(v) => format!("{v}"),
            prost_reflect::Value::I64(v) => format!("{v}"),
            prost_reflect::Value::U32(v) => format!("{v}"),
            prost_reflect::Value::U64(v) => format!("{v}"),
            prost_reflect::Value::F32(v) => format!("{v}"),
            prost_reflect::Value::F64(v) => format!("{v}"),
            prost_reflect::Value::String(v) => v.to_string(),
            prost_reflect::Value::Bytes(v) => {
                if byte_to_string {
                    format!("{}", String::from_utf8_lossy(v))
                } else {
                    format!("{v:x?}")
                }
            }
            prost_reflect::Value::EnumNumber(v) => format!("{v:?}[enum]"),
            prost_reflect::Value::Message(v) => Self::dynamic_message_to_string(v, byte_to_string),
            prost_reflect::Value::List(v) => {
                let list_str = v
                    .iter()
                    .map(|v| Self::value_to_string(v, byte_to_string))
                    .join(", ");
                format!("[{list_str}]")
            }
            prost_reflect::Value::Map(hash_map) => {
                let map_str = hash_map
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            Self::map_key_to_string(k),
                            Self::value_to_string(v, byte_to_string)
                        )
                    })
                    .join(", ");
                format!("{{{map_str}}}")
            }
        }
    }
    fn map_key_to_string(k: &prost_reflect::MapKey) -> String {
        match k {
            prost_reflect::MapKey::Bool(v) => format!("{v}"),
            prost_reflect::MapKey::I32(v) => format!("{v}"),
            prost_reflect::MapKey::I64(v) => format!("{v}"),
            prost_reflect::MapKey::U32(v) => format!("{v}"),
            prost_reflect::MapKey::U64(v) => format!("{v}"),
            prost_reflect::MapKey::String(v) => v.to_string(),
        }
    }
    /// Convert a JSON Value into protobuf-encoded bytes.
    ///
    /// * `normalize_enum` — when true, enum string values are uppercased to
    ///   match protobuf enum names before deserialization.
    /// * `ignore_unknown_fields` — when true, unknown JSON keys are silently
    ///   ignored instead of causing an error.
    pub fn json_value_to_message(
        descriptor: MessageDescriptor,
        json_value: &serde_json::Value,
        normalize_enum: bool,
        ignore_unknown_fields: bool,
    ) -> Result<Vec<u8>> {
        // Remap oneof group names to actual field names
        let remapped = Self::remap_oneof_group_names(&descriptor, json_value);
        let input = remapped.as_ref().unwrap_or(json_value);

        let normalized = if normalize_enum {
            Self::normalize_enum_values(&descriptor, input)
        } else {
            None
        };
        let target = normalized.as_ref().unwrap_or(input);
        let dynamic_message = if ignore_unknown_fields {
            let options = DeserializeOptions::new().deny_unknown_fields(false);
            DynamicMessage::deserialize_with_options(descriptor, target, &options)
        } else {
            DynamicMessage::deserialize(descriptor, target)
        }?;
        Ok(dynamic_message.encode_to_vec())
    }
    /// Convert JSON string to protobuf-encoded bytes.
    ///
    /// When `normalize_enum` is false a streaming deserializer is used, avoiding
    /// an intermediate `serde_json::Value` allocation (memory-efficient for large
    /// payloads such as base64-encoded binary fields).
    /// When true the JSON is first parsed into a Value so that enum string values
    /// can be uppercased to match protobuf enum names.
    ///
    /// Unknown fields are always rejected (deny_unknown_fields=true).
    /// If you need to ignore unknown fields, parse into `serde_json::Value`
    /// yourself and call `json_value_to_message` with `ignore_unknown_fields=true`.
    pub fn json_to_message(
        descriptor: MessageDescriptor,
        json_str: &str,
        normalize_enum: bool,
    ) -> Result<Vec<u8>> {
        let dynamic_message = Self::deserialize_json_str(descriptor, json_str, normalize_enum)?;
        Ok(dynamic_message.encode_to_vec())
    }

    /// Deserialize a JSON string into a DynamicMessage, optionally normalizing
    /// enum values.  When `normalize_enum` is true the JSON is fully parsed into
    /// `serde_json::Value` first (higher memory usage).  When false a streaming
    /// deserializer is used (memory-efficient for large payloads).
    fn deserialize_json_str(
        descriptor: MessageDescriptor,
        json: &str,
        normalize_enum: bool,
    ) -> Result<DynamicMessage> {
        if normalize_enum {
            let json_value: serde_json::Value =
                serde_json::from_str(json).context("Failed to parse JSON string")?;
            let normalized = Self::normalize_enum_values(&descriptor, &json_value);
            let target = normalized.as_ref().unwrap_or(&json_value);
            Ok(DynamicMessage::deserialize(descriptor, target)?)
        } else {
            let mut deserializer = Deserializer::from_str(json);
            let dynamic_message = DynamicMessage::deserialize(descriptor, &mut deserializer)?;
            deserializer.end()?;
            Ok(dynamic_message)
        }
    }

    /// Remap JSON keys that match protobuf `oneof` group names to the appropriate
    /// concrete field name.
    ///
    /// Protobuf JSON mapping requires the actual field name (e.g. `json_body`),
    /// not the oneof group name (e.g. `request`).  Workflow DSLs and other
    /// human-authored JSON often use the group name, so we detect that case and
    /// pick the best-matching field inside the oneof.
    ///
    /// Returns `None` when no remapping was needed (zero-copy path).
    fn remap_oneof_group_names(
        descriptor: &MessageDescriptor,
        json_value: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        let serde_json::Value::Object(map) = json_value else {
            return None;
        };

        // Collect oneof group names that appear as JSON keys but are NOT real field names.
        let mut renames: Vec<(String, String, serde_json::Value)> = Vec::new();

        for oneof in descriptor.oneofs() {
            let group_name = oneof.name().to_string();

            // Skip if the group name is already a real field name (unlikely but defensive).
            if descriptor.get_field_by_name(&group_name).is_some()
                || descriptor.get_field_by_json_name(&group_name).is_some()
            {
                continue;
            }

            let value = map.get(&group_name);

            let Some(value) = value else {
                continue;
            };

            // Pick the best field: match by JSON value type.
            let fields: Vec<_> = oneof.fields().collect();
            let target_field = Self::pick_oneof_field_for_value(&fields, value);

            if let Some(field) = target_field {
                renames.push((
                    group_name.clone(),
                    field.json_name().to_string(),
                    value.clone(),
                ));
            }
        }

        if renames.is_empty() {
            return None;
        }

        let mut new_map = map.clone();
        for (old_key, new_key, value) in renames {
            new_map.remove(&old_key);
            new_map.insert(new_key, value);
        }
        Some(serde_json::Value::Object(new_map))
    }

    /// Pick the oneof field whose protobuf type best matches the JSON value.
    fn pick_oneof_field_for_value<'a>(
        fields: &'a [prost_reflect::FieldDescriptor],
        value: &serde_json::Value,
    ) -> Option<&'a prost_reflect::FieldDescriptor> {
        match value {
            serde_json::Value::String(_) => {
                // Prefer string fields; fall back to bytes.
                fields
                    .iter()
                    .find(|f| matches!(f.kind(), Kind::String))
                    .or_else(|| fields.iter().find(|f| matches!(f.kind(), Kind::Bytes)))
            }
            serde_json::Value::Object(_) => {
                fields.iter().find(|f| matches!(f.kind(), Kind::Message(_)))
            }
            serde_json::Value::Bool(_) => fields.iter().find(|f| matches!(f.kind(), Kind::Bool)),
            serde_json::Value::Number(n) => {
                if n.is_f64() {
                    fields
                        .iter()
                        .find(|f| matches!(f.kind(), Kind::Double | Kind::Float))
                } else {
                    fields.iter().find(|f| {
                        matches!(
                            f.kind(),
                            Kind::Int32
                                | Kind::Int64
                                | Kind::Uint32
                                | Kind::Uint64
                                | Kind::Sint32
                                | Kind::Sint64
                                | Kind::Fixed32
                                | Kind::Fixed64
                                | Kind::Sfixed32
                                | Kind::Sfixed64
                        )
                    })
                }
            }
            // Arrays and null: no good heuristic — skip.
            _ => None,
        }
    }

    /// Normalize enum string values in JSON to match protobuf enum names (UPPER_SNAKE_CASE).
    /// Returns None if no normalization was needed (zero-copy path).
    fn normalize_enum_values(
        descriptor: &MessageDescriptor,
        json_value: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        let serde_json::Value::Object(map) = json_value else {
            return None;
        };
        // The caller's own JSON: matching it against the type's fields would
        // rewrite user strings that happen to look like enum values.
        if is_dynamic_json_type(descriptor) {
            return None;
        }
        Self::normalize_map_entries(map, |key, value| {
            let field = descriptor
                .get_field_by_json_name(key)
                .or_else(|| descriptor.get_field_by_name(key));
            field
                .as_ref()
                .and_then(|fd| Self::normalize_field_value(fd, value))
        })
    }

    /// Returns Some only when the value was actually changed.
    ///
    /// Normalization strategy (tried in order, first match wins):
    /// 1. Exact match — no change needed.
    /// 2. Simple uppercase — e.g. "running" → "RUNNING".
    /// 3. camelCase to UPPER_SNAKE_CASE — e.g. "runningFast" → "RUNNING_FAST".
    ///
    /// NOTE: This does not add enum name prefixes (e.g. "system" will NOT become
    /// "ROLE_SYSTEM").  If prefix-based matching is needed in the future, extend
    /// the `Kind::Enum` arm to iterate `enum_desc.values()` and try stripping a
    /// common prefix before comparison.
    fn normalize_field_value(
        field_desc: &prost_reflect::FieldDescriptor,
        value: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        match field_desc.kind() {
            Kind::Enum(enum_desc) => match value {
                serde_json::Value::String(s) => {
                    if enum_desc.get_value_by_name(s).is_some() {
                        None
                    } else {
                        let upper = s.to_uppercase();
                        if enum_desc.get_value_by_name(&upper).is_some() {
                            Some(serde_json::Value::String(upper))
                        } else {
                            let upper_snake = crate::text::TextUtil::camel_to_upper_snake(s);
                            if upper_snake != upper
                                && enum_desc.get_value_by_name(&upper_snake).is_some()
                            {
                                Some(serde_json::Value::String(upper_snake))
                            } else {
                                None
                            }
                        }
                    }
                }
                serde_json::Value::Array(arr) => Self::normalize_array_elements(arr, |item| {
                    Self::normalize_field_value(field_desc, item)
                }),
                _ => None,
            },
            Kind::Message(msg_desc) if field_desc.is_map() => {
                // Handle map<K, V> where V might be an enum type
                let value_field = msg_desc
                    .fields()
                    .find(|f| f.number() == MAP_VALUE_FIELD_NUMBER)?;
                let serde_json::Value::Object(map) = value else {
                    return None;
                };
                Self::normalize_map_entries(map, |_key, v| {
                    Self::normalize_field_value(&value_field, v)
                })
            }
            Kind::Message(msg_desc) => match value {
                serde_json::Value::Object(_) => Self::normalize_enum_values(&msg_desc, value),
                serde_json::Value::Array(arr) => Self::normalize_array_elements(arr, |item| {
                    Self::normalize_enum_values(&msg_desc, item)
                }),
                _ => None,
            },
            _ => None,
        }
    }

    /// Apply a transform to map entries, lazily cloning only when at least one value changes.
    /// Returns None if no entry was modified (zero-copy path).
    ///
    /// The lazy-copy uses an index to copy preceding entries on first mutation.
    /// This works correctly regardless of iteration order (BTreeMap default or
    /// IndexMap with serde_json's `preserve_order` feature).
    fn normalize_map_entries(
        map: &serde_json::Map<String, serde_json::Value>,
        mut transform: impl FnMut(&str, &serde_json::Value) -> Option<serde_json::Value>,
    ) -> Option<serde_json::Value> {
        let mut patched: Option<serde_json::Map<String, serde_json::Value>> = None;
        for (i, (key, value)) in map.iter().enumerate() {
            let new_value = transform(key, value);
            if let Some(nv) = new_value {
                let out = patched.get_or_insert_with(|| {
                    map.iter()
                        .take(i)
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                });
                out.insert(key.clone(), nv);
            } else if let Some(ref mut out) = patched {
                out.insert(key.clone(), value.clone());
            }
        }
        patched.map(serde_json::Value::Object)
    }

    /// Apply a normalization function to array elements, cloning only when at least one changes.
    fn normalize_array_elements(
        arr: &[serde_json::Value],
        mut normalize_fn: impl FnMut(&serde_json::Value) -> Option<serde_json::Value>,
    ) -> Option<serde_json::Value> {
        let mut patched: Option<Vec<serde_json::Value>> = None;
        for (i, item) in arr.iter().enumerate() {
            let new_item = normalize_fn(item);
            if let Some(ni) = new_item {
                let out = patched.get_or_insert_with(|| arr.iter().take(i).cloned().collect());
                out.push(ni);
            } else if let Some(ref mut out) = patched {
                out.push(item.clone());
            }
        }
        patched.map(serde_json::Value::Array)
    }

    /// Convert Protobuf MessageDescriptor to JSON Schema
    ///
    /// This utility enables automatic JSON Schema generation from Protobuf definitions.
    /// Plugin developers only need to implement method_proto_map(), and JSON Schema
    /// will be generated automatically via the default implementation of method_json_schema_map().
    ///
    /// # Arguments
    /// * `descriptor` - Protobuf MessageDescriptor to convert
    ///
    /// # Returns
    /// JSON Schema as serde_json::Value
    ///
    /// # Example
    /// ```ignore
    /// let proto_string = r#"
    ///     message CommandArgs {
    ///         string command = 1;
    ///         repeated string args = 2;
    ///         optional int32 timeout_ms = 3;
    ///     }
    /// "#;
    /// let descriptor = ProtobufDescriptor::new(&proto_string)?;
    /// let msg_descriptor = descriptor.get_message_by_name("CommandArgs")?;
    /// let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);
    /// ```
    pub fn message_descriptor_to_json_schema(descriptor: &MessageDescriptor) -> serde_json::Value {
        Self::message_to_json_schema(descriptor, &mut Vec::new())
    }

    /// `visiting` holds the messages being expanded, so a recursive message
    /// (directly or through others) ends as a plain object instead of
    /// expanding forever.
    fn message_to_json_schema(
        descriptor: &MessageDescriptor,
        visiting: &mut Vec<MessageDescriptor>,
    ) -> serde_json::Value {
        if let Some(schema) = Self::well_known_json_schema(descriptor) {
            return schema;
        }
        if visiting.contains(descriptor) {
            return serde_json::json!({"type": "object"});
        }
        visiting.push(descriptor.clone());

        let mut properties = serde_json::Map::new();
        let mut required_fields = Vec::new();

        for field in descriptor.fields() {
            let field_schema = Self::field_to_json_schema(&field, visiting);
            properties.insert(field.json_name().to_string(), field_schema);

            // Proto3: all fields are optional by default, except for explicitly required
            // For JSON Schema, we treat non-optional, non-repeated, non-map fields as required
            if !field.is_list()
                && !field.is_map()
                && field.cardinality() == prost_reflect::Cardinality::Required
            {
                required_fields.push(field.json_name().to_string());
            }
        }
        visiting.pop();

        let mut schema = serde_json::json!({
            "type": "object",
            "properties": properties,
        });

        if !required_fields.is_empty() {
            schema["required"] = serde_json::Value::Array(
                required_fields
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            );
        }

        schema
    }

    /// The JSON Schema of each of `DYNAMIC_JSON_TYPES`.
    fn well_known_json_schema(descriptor: &MessageDescriptor) -> Option<serde_json::Value> {
        match descriptor.full_name() {
            "google.protobuf.Struct" => Some(serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": true
            })),
            "google.protobuf.Value" => Some(serde_json::json!({})),
            "google.protobuf.ListValue" => Some(serde_json::json!({"type": "array", "items": {}})),
            _ => None,
        }
    }

    /// Convert Protobuf FieldDescriptor to JSON Schema
    fn field_to_json_schema(
        field: &prost_reflect::FieldDescriptor,
        visiting: &mut Vec<MessageDescriptor>,
    ) -> serde_json::Value {
        if field.is_list() {
            // Repeated field -> array
            return serde_json::json!({
                "type": "array",
                "items": Self::kind_to_json_schema(&field.kind(), visiting)
            });
        }

        if field.is_map() {
            // Map field -> object with additionalProperties
            // For map<K, V>, we need to get the value type from the map entry message
            if let prost_reflect::Kind::Message(map_entry) = field.kind() {
                // Map entry has two fields: key (field 1) and value (field 2)
                if let Some(value_field) = map_entry
                    .fields()
                    .find(|f| f.number() == MAP_VALUE_FIELD_NUMBER)
                {
                    return serde_json::json!({
                        "type": "object",
                        "additionalProperties": Self::kind_to_json_schema(&value_field.kind(), visiting)
                    });
                }
            }
            // Fallback for malformed map
            return serde_json::json!({
                "type": "object",
                "additionalProperties": true
            });
        }

        Self::kind_to_json_schema(&field.kind(), visiting)
    }

    /// Convert Protobuf Kind to JSON Schema type
    fn kind_to_json_schema(
        kind: &prost_reflect::Kind,
        visiting: &mut Vec<MessageDescriptor>,
    ) -> serde_json::Value {
        match kind {
            prost_reflect::Kind::Double | prost_reflect::Kind::Float => {
                serde_json::json!({"type": "number"})
            }
            prost_reflect::Kind::Int32
            | prost_reflect::Kind::Sint32
            | prost_reflect::Kind::Sfixed32
            | prost_reflect::Kind::Int64
            | prost_reflect::Kind::Sint64
            | prost_reflect::Kind::Sfixed64
            | prost_reflect::Kind::Uint32
            | prost_reflect::Kind::Fixed32
            | prost_reflect::Kind::Uint64
            | prost_reflect::Kind::Fixed64 => {
                serde_json::json!({"type": "integer"})
            }
            prost_reflect::Kind::Bool => serde_json::json!({"type": "boolean"}),
            prost_reflect::Kind::String => serde_json::json!({"type": "string"}),
            prost_reflect::Kind::Bytes => {
                serde_json::json!({"type": "string", "format": "byte"})
            }
            prost_reflect::Kind::Message(msg_desc) => {
                Self::message_to_json_schema(msg_desc, visiting)
            }
            prost_reflect::Kind::Enum(enum_desc) => {
                // Enum -> string with enum values
                let enum_values: Vec<_> = enum_desc
                    .values()
                    .map(|v| serde_json::Value::String(v.name().to_string()))
                    .collect();
                serde_json::json!({
                    "type": "string",
                    "enum": enum_values
                })
            }
        }
    }
}

// create test
#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use itertools::Itertools;
    use prost::Message;
    use prost_reflect::ReflectMessage;
    use std::io::{Cursor, Write};

    struct ProtobufDescriptorImpl {}
    impl ProtobufDescriptorLoader for ProtobufDescriptorImpl {}

    #[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, ::prost::Message)]
    pub struct TestArg {
        #[prost(string, repeated, tag = "1")]
        pub args: ::prost::alloc::vec::Vec<::prost::alloc::string::String>,
    }

    #[test]
    fn test_load_protobuf_descriptor() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        package jobworkerp.data;

        message Job {
            string id = 1;
            string name = 2;
            string description = 3;
        }
        "#;
        let descriptor_pool = ProtobufDescriptorImpl::build_protobuf_descriptor(proto_string)?;
        println!(
            "messages:{:?}",
            descriptor_pool.all_messages().collect_vec()
        );
        assert!(!descriptor_pool.all_messages().collect_vec().is_empty());
        let job_descriptor = descriptor_pool
            .get_message_by_name("jobworkerp.data.Job")
            .unwrap();
        job_descriptor
            .fields()
            .for_each(|field| println!("field:{field:?}"));
        assert_eq!(job_descriptor.full_name(), "jobworkerp.data.Job");
        assert_eq!(job_descriptor.package_name(), "jobworkerp.data");
        assert_eq!(job_descriptor.name(), "Job");
        Ok(())
    }

    fn build(proto: &str) -> Result<DescriptorPool> {
        ProtobufDescriptorImpl::build_protobuf_descriptor(proto)
    }

    fn file_names(pool: &DescriptorPool) -> Vec<String> {
        pool.files().map(|f| f.name().to_string()).collect()
    }

    fn message_names(pool: &DescriptorPool) -> Vec<String> {
        pool.all_messages()
            .map(|m| m.full_name().to_string())
            .collect()
    }

    #[test]
    fn test_build_protobuf_descriptor_proto3_features() -> Result<()> {
        let pool = build(
            r#"
            syntax = "proto3";
            package demo.v1;
            enum Color { COLOR_UNSPECIFIED = 0; RED = 1; }
            message Outer {
              message Inner { int32 depth = 1; }
              optional string label = 1;
              map<string, Inner> children = 2;
              oneof choice { string text = 3; Color color = 4; }
              repeated Inner items = 5;
            }
            service Echo { rpc Call(Outer) returns (Outer.Inner); }
            "#,
        )?;
        let outer = pool.get_message_by_name("demo.v1.Outer").unwrap();
        let field = |name| outer.get_field_by_name(name).unwrap();
        assert!(field("label").supports_presence());
        assert!(field("children").is_map());
        assert!(
            outer
                .oneofs()
                .any(|o| o.name() == "choice" && !o.is_synthetic())
        );
        assert_eq!(field("text").json_name(), "text");
        assert!(pool.get_enum_by_name("demo.v1.Color").is_some());
        let call = pool.get_service_by_name("demo.v1.Echo").unwrap();
        assert_eq!(
            call.methods().next().unwrap().output().full_name(),
            "demo.v1.Outer.Inner"
        );
        // Without imports, the first message of the source comes first.
        assert_eq!(
            message_names(&pool).first().map(String::as_str),
            Some("demo.v1.Outer")
        );
        Ok(())
    }

    #[test]
    fn test_build_protobuf_descriptor_proto2() -> Result<()> {
        let pool = build(
            r#"
            syntax = "proto2";
            message Legacy {
              required string id = 1;
              optional int32 retries = 2 [default = 3];
            }
            "#,
        )?;
        let legacy = pool.get_message_by_name("Legacy").unwrap();
        assert!(legacy.get_field_by_name("id").unwrap().is_required());
        assert_eq!(
            legacy.get_field_by_name("retries").unwrap().default_value(),
            prost_reflect::Value::I32(3)
        );
        Ok(())
    }

    // Well-known imports resolve without an include path, and imported files
    // precede the importing one, as protoc --include_imports orders them.
    #[test]
    fn test_build_protobuf_descriptor_resolves_well_known_imports() -> Result<()> {
        let pool = build(
            r#"
            syntax = "proto3";
            import "google/protobuf/timestamp.proto";
            import "google/protobuf/empty.proto";
            import "google/protobuf/struct.proto";
            message Event {
              google.protobuf.Timestamp at = 1;
              google.protobuf.Struct payload = 2;
            }
            service Events { rpc Clear(google.protobuf.Empty) returns (Event); }
            "#,
        )?;
        assert_eq!(
            file_names(&pool),
            [
                "google/protobuf/timestamp.proto",
                "google/protobuf/empty.proto",
                "google/protobuf/struct.proto",
                "temp.proto",
            ]
        );
        assert_eq!(
            message_names(&pool).last().map(String::as_str),
            Some("Event")
        );
        let at = pool
            .get_message_by_name("Event")
            .unwrap()
            .get_field_by_name("at");
        let at_kind = at.unwrap().kind();
        assert_eq!(
            at_kind.as_message().unwrap().full_name(),
            "google.protobuf.Timestamp"
        );
        Ok(())
    }

    // Errors on user-supplied protos must say where the source is wrong.
    #[test]
    fn test_build_protobuf_descriptor_rejects_invalid_proto() {
        let message = |proto: &str| format!("{:#}", build(proto).unwrap_err());
        let syntax = message("syntax = \"proto3\";\nmessage A {\n  string id = ;\n}\n");
        assert!(syntax.contains("temp.proto:3:"), "{syntax}");
        let import = message("syntax = \"proto3\";\nimport \"other/dep.proto\";\n");
        assert!(import.contains("temp.proto:2:"), "{import}");
        assert!(import.contains("other/dep.proto"), "{import}");
        let unknown_type = message("syntax = \"proto3\";\nmessage A {\n  Missing m = 1;\n}\n");
        assert!(unknown_type.contains("temp.proto:3:"), "{unknown_type}");
        assert!(unknown_type.contains("Missing"), "{unknown_type}");
    }

    // Editions are not supported: they are reported as an error, not a panic.
    #[test]
    fn test_build_protobuf_descriptor_rejects_editions() {
        assert!(build("edition = \"2023\"; message Ed { string id = 1; }").is_err());
    }

    #[test]
    fn test_build_protobuf_descriptor_empty_source_has_no_message() -> Result<()> {
        let pool = build("")?;
        assert!(message_names(&pool).is_empty());
        Ok(())
    }

    #[test]
    fn test_read_by_protobuf_descriptor() -> Result<()> {
        let proto_string = r#"
syntax = "proto3";

// only for test
// job args
message TestArg {
  repeated string args = 1;
}
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let test_arg_descriptor = descriptor.get_message_by_name("TestArg").unwrap();
        assert_eq!(test_arg_descriptor.full_name(), "TestArg");
        assert_eq!(test_arg_descriptor.package_name(), "");
        assert_eq!(test_arg_descriptor.name(), "TestArg");
        let message = descriptor.get_message_by_name_from_bytes(
            "TestArg",
            TestArg {
                args: vec!["fuga".to_string(), "hoge".to_string()],
            }
            .encode_to_vec()
            .as_slice(),
        )?;
        assert_eq!(message.descriptor().name(), "TestArg");
        let args_field = message.get_field_by_name("args").unwrap();
        let args_list = args_field.as_list().unwrap();
        let args: Vec<&str> = args_list.iter().flat_map(|v| v.as_str()).collect_vec();
        assert_eq!(args, vec!["fuga", "hoge"]);

        Ok(())
    }

    #[test]
    fn test_get_message_from_json() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        package jobworkerp.data;

        message Job {
            int64 id = 1;
            string job_name = 2;
            string description = 3;
            repeated string tags = 4;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        assert_eq!(
            descriptor.get_message_names(),
            vec!["jobworkerp.data.Job".to_string()]
        );
        let json = r#"
        {
            "id": 1,
            "jobName": "test name",
            "description": "test desc:\n あいうえお",
            "tags": ["tag1", "tag2"]
        }
        "#;
        let message =
            descriptor.get_message_by_name_from_json("jobworkerp.data.Job", json, true)?;

        assert_eq!(message.descriptor().name(), "Job");
        assert_eq!(
            message.get_field_by_name("id").unwrap().as_i64().unwrap(),
            1
        );
        assert_eq!(
            message
                .get_field_by_name("job_name")
                .unwrap()
                .as_str()
                .unwrap(),
            "test name"
        );
        assert_eq!(
            message
                .get_field_by_name("description")
                .unwrap()
                .as_str()
                .unwrap(),
            "test desc:\n あいうえお"
        );
        let tags_field = message.get_field_by_name("tags").unwrap();
        let tags_list = tags_field.as_list().unwrap();
        let tags: Vec<&str> = tags_list.iter().flat_map(|v| v.as_str()).collect_vec();
        assert_eq!(tags, vec!["tag1", "tag2"]);

        ProtobufDescriptor::print_dynamic_message(&message, true);

        let bytes = message.encode_to_vec();
        let cursor = Cursor::new(bytes);
        let mes = DynamicMessage::decode(
            descriptor
                .get_message_by_name("jobworkerp.data.Job")
                .unwrap(),
            cursor,
        )?;
        println!("message:{mes:?}");
        std::io::stdout().flush()?;
        assert_eq!(message, mes);
        assert_eq!(
            ProtobufDescriptor::dynamic_message_to_string(&message, false),
            "id: 1\njob_name: test name\ndescription: test desc:\n あいうえお\ntags: [tag1, tag2]\n"
                .to_string()
        );
        let json = ProtobufDescriptor::message_to_json_value(&message)?;
        assert_eq!(
            json,
            serde_json::json!({
                "id": "1", // XXX string?
                "jobName": "test name",
                "description": "test desc:\n あいうえお",
                "tags": ["tag1", "tag2"]
            })
        );
        Ok(())
    }

    #[test]
    fn test_get_messages_lists_source_messages_before_imported_ones() -> Result<()> {
        let descriptor = ProtobufDescriptor::new(
            r#"
            syntax = "proto3";
            import "google/protobuf/struct.proto";
            message ToolArgs {
              message Nested { int64 limit = 1; }
              google.protobuf.Struct arguments = 1;
              Nested nested = 2;
            }
            message Second { string name = 1; }
            "#,
        )?;
        let names = descriptor.get_message_names();
        assert_eq!(names[..3], ["ToolArgs", "ToolArgs.Nested", "Second"]);
        assert!(names.iter().any(|name| name == "google.protobuf.Struct"));
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_maps_struct_types() -> Result<()> {
        let descriptor = ProtobufDescriptor::new(
            r#"
            syntax = "proto3";
            import "google/protobuf/struct.proto";
            message ToolArgs {
              google.protobuf.Struct arguments = 1;
              repeated google.protobuf.Struct items = 2;
              google.protobuf.Value any = 3;
              google.protobuf.ListValue list = 4;
            }
            "#,
        )?;
        let message = descriptor.get_message_by_name("ToolArgs").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&message);

        let props = json_schema["properties"].as_object().unwrap();
        let object = serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": true
        });
        assert_eq!(props["arguments"], object);
        assert_eq!(
            props["items"],
            serde_json::json!({"type": "array", "items": object})
        );
        assert_eq!(props["any"], serde_json::json!({}));
        assert_eq!(
            props["list"],
            serde_json::json!({"type": "array", "items": {}})
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_stops_at_recursive_messages() -> Result<()> {
        let descriptor = ProtobufDescriptor::new(
            r#"
            syntax = "proto3";
            message Tree {
              string name = 1;
              repeated Tree children = 2;
              Leaf leaf = 3;
            }
            message Leaf { Tree owner = 1; int32 size = 2; }
            "#,
        )?;
        let message = descriptor.get_message_by_name("Tree").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&message);

        let props = &json_schema["properties"];
        assert_eq!(props["name"]["type"], "string");
        assert_eq!(
            props["children"]["items"],
            serde_json::json!({"type": "object"})
        );
        assert_eq!(props["leaf"]["properties"]["size"]["type"], "integer");
        assert_eq!(
            props["leaf"]["properties"]["owner"],
            serde_json::json!({"type": "object"})
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_basic_types() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        message CommandArgs {
            string command = 1;
            repeated string args = 2;
            int32 timeout_ms = 3;
            bool verbose = 4;
            double priority = 5;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("CommandArgs").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        // Verify structure
        assert_eq!(json_schema["type"], "object");
        assert!(json_schema["properties"].is_object());

        // Verify field types
        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["command"]["type"], "string");
        assert_eq!(props["args"]["type"], "array");
        assert_eq!(props["args"]["items"]["type"], "string");
        assert_eq!(props["timeoutMs"]["type"], "integer");
        assert_eq!(props["verbose"]["type"], "boolean");
        assert_eq!(props["priority"]["type"], "number");

        println!(
            "JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_nested_message() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        message Address {
            string street = 1;
            string city = 2;
        }

        message Person {
            string name = 1;
            int32 age = 2;
            Address address = 3;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("Person").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["name"]["type"], "string");
        assert_eq!(props["age"]["type"], "integer");

        // Verify nested message
        let address_schema = &props["address"];
        assert_eq!(address_schema["type"], "object");
        let address_props = address_schema["properties"].as_object().unwrap();
        assert_eq!(address_props["street"]["type"], "string");
        assert_eq!(address_props["city"]["type"], "string");

        println!(
            "JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_enum() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        enum Status {
            UNKNOWN = 0;
            PENDING = 1;
            RUNNING = 2;
            COMPLETED = 3;
        }

        message Task {
            string name = 1;
            Status status = 2;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("Task").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["name"]["type"], "string");

        // Verify enum field
        let status_schema = &props["status"];
        assert_eq!(status_schema["type"], "string");
        let enum_values = status_schema["enum"].as_array().unwrap();
        assert_eq!(enum_values.len(), 4);
        assert!(enum_values.contains(&serde_json::Value::String("UNKNOWN".to_string())));
        assert!(enum_values.contains(&serde_json::Value::String("PENDING".to_string())));
        assert!(enum_values.contains(&serde_json::Value::String("RUNNING".to_string())));
        assert!(enum_values.contains(&serde_json::Value::String("COMPLETED".to_string())));

        println!(
            "JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_map() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        message Config {
            string name = 1;
            map<string, string> labels = 2;
            map<string, int32> counters = 3;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("Config").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["name"]["type"], "string");

        // Verify map<string, string>
        let labels_schema = &props["labels"];
        assert_eq!(labels_schema["type"], "object");
        assert_eq!(labels_schema["additionalProperties"]["type"], "string");

        // Verify map<string, int32>
        let counters_schema = &props["counters"];
        assert_eq!(counters_schema["type"], "object");
        assert_eq!(counters_schema["additionalProperties"]["type"], "integer");

        println!(
            "JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_deeply_nested_message() -> Result<()> {
        // Test case for 3+ levels of nested messages
        let proto_string = r#"
        syntax = "proto3";

        message GeoCoordinates {
            double latitude = 1;
            double longitude = 2;
        }

        message Location {
            string name = 1;
            GeoCoordinates coordinates = 2;
        }

        message Address {
            string street = 1;
            string city = 2;
            Location location = 3;
        }

        message Company {
            string name = 1;
            Address headquarters = 2;
        }

        message Person {
            string name = 1;
            int32 age = 2;
            Company employer = 3;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("Person").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        // Level 1: Person
        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["name"]["type"], "string");
        assert_eq!(props["age"]["type"], "integer");

        // Level 2: Company (nested in Person)
        let company_schema = &props["employer"];
        assert_eq!(company_schema["type"], "object");
        let company_props = company_schema["properties"].as_object().unwrap();
        assert_eq!(company_props["name"]["type"], "string");

        // Level 3: Address (nested in Company)
        let address_schema = &company_props["headquarters"];
        assert_eq!(address_schema["type"], "object");
        let address_props = address_schema["properties"].as_object().unwrap();
        assert_eq!(address_props["street"]["type"], "string");
        assert_eq!(address_props["city"]["type"], "string");

        // Level 4: Location (nested in Address)
        let location_schema = &address_props["location"];
        assert_eq!(location_schema["type"], "object");
        let location_props = location_schema["properties"].as_object().unwrap();
        assert_eq!(location_props["name"]["type"], "string");

        // Level 5: GeoCoordinates (nested in Location)
        let coords_schema = &location_props["coordinates"];
        assert_eq!(coords_schema["type"], "object");
        let coords_props = coords_schema["properties"].as_object().unwrap();
        assert_eq!(coords_props["latitude"]["type"], "number");
        assert_eq!(coords_props["longitude"]["type"], "number");

        println!(
            "Deeply nested JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_nested_with_arrays() -> Result<()> {
        // Test case for nested messages with repeated fields (arrays)
        let proto_string = r#"
        syntax = "proto3";

        message Tag {
            string key = 1;
            string value = 2;
        }

        message Metadata {
            string description = 1;
            repeated Tag tags = 2;
        }

        message Item {
            string name = 1;
            Metadata metadata = 2;
        }

        message Category {
            string name = 1;
            repeated Item items = 2;
        }

        message Catalog {
            string title = 1;
            repeated Category categories = 2;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("Catalog").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        // Level 1: Catalog
        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["title"]["type"], "string");

        // Level 2: Category array
        let categories_schema = &props["categories"];
        assert_eq!(categories_schema["type"], "array");
        let category_item = &categories_schema["items"];
        assert_eq!(category_item["type"], "object");
        let category_props = category_item["properties"].as_object().unwrap();
        assert_eq!(category_props["name"]["type"], "string");

        // Level 3: Item array (nested in Category)
        let items_schema = &category_props["items"];
        assert_eq!(items_schema["type"], "array");
        let item_schema = &items_schema["items"];
        assert_eq!(item_schema["type"], "object");
        let item_props = item_schema["properties"].as_object().unwrap();
        assert_eq!(item_props["name"]["type"], "string");

        // Level 4: Metadata (nested in Item)
        let metadata_schema = &item_props["metadata"];
        assert_eq!(metadata_schema["type"], "object");
        let metadata_props = metadata_schema["properties"].as_object().unwrap();
        assert_eq!(metadata_props["description"]["type"], "string");

        // Level 5: Tag array (nested in Metadata)
        let tags_schema = &metadata_props["tags"];
        assert_eq!(tags_schema["type"], "array");
        let tag_schema = &tags_schema["items"];
        assert_eq!(tag_schema["type"], "object");
        let tag_props = tag_schema["properties"].as_object().unwrap();
        assert_eq!(tag_props["key"]["type"], "string");
        assert_eq!(tag_props["value"]["type"], "string");

        println!(
            "Nested arrays JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_nested_with_maps() -> Result<()> {
        // Test case for nested messages with map fields
        let proto_string = r#"
        syntax = "proto3";

        message Attribute {
            string type = 1;
            string value = 2;
        }

        message Properties {
            map<string, string> labels = 1;
            map<string, Attribute> attributes = 2;
        }

        message Resource {
            string name = 1;
            Properties properties = 2;
        }

        message Namespace {
            string name = 1;
            map<string, Resource> resources = 2;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("Namespace").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        // Level 1: Namespace
        let props = json_schema["properties"].as_object().unwrap();
        assert_eq!(props["name"]["type"], "string");

        // Level 2: Resource map
        let resources_schema = &props["resources"];
        assert_eq!(resources_schema["type"], "object");
        let resource_schema = &resources_schema["additionalProperties"];
        assert_eq!(resource_schema["type"], "object");
        let resource_props = resource_schema["properties"].as_object().unwrap();
        assert_eq!(resource_props["name"]["type"], "string");

        // Level 3: Properties (nested in Resource)
        let properties_schema = &resource_props["properties"];
        assert_eq!(properties_schema["type"], "object");
        let properties_props = properties_schema["properties"].as_object().unwrap();

        // Level 4: labels map (map<string, string>)
        let labels_schema = &properties_props["labels"];
        assert_eq!(labels_schema["type"], "object");
        assert_eq!(labels_schema["additionalProperties"]["type"], "string");

        // Level 4: attributes map (map<string, Attribute>)
        let attributes_schema = &properties_props["attributes"];
        assert_eq!(attributes_schema["type"], "object");
        let attribute_schema = &attributes_schema["additionalProperties"];
        assert_eq!(attribute_schema["type"], "object");
        let attribute_props = attribute_schema["properties"].as_object().unwrap();
        assert_eq!(attribute_props["type"]["type"], "string");
        assert_eq!(attribute_props["value"]["type"], "string");

        println!(
            "Nested maps JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );
        Ok(())
    }

    // --- Tests for normalize_enum_values ---

    /// Helper: build descriptor and round-trip JSON through json_value_to_message,
    /// then decode back to DynamicMessage and return the JSON representation.
    fn roundtrip_json(
        proto_string: &str,
        message_name: &str,
        json_value: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_desc = descriptor.get_message_by_name(message_name).unwrap();
        let bytes =
            ProtobufDescriptor::json_value_to_message(msg_desc.clone(), json_value, true, true)?;
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(bytes))?;
        ProtobufDescriptor::message_to_json_value(&decoded)
    }

    #[test]
    fn test_normalize_enum_no_change_when_uppercase() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; }
        message Msg { Role role = 1; string text = 2; }
        "#;
        let input = serde_json::json!({"role": "SYSTEM", "text": "hello"});
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Msg").unwrap();

        // normalize_enum_values should return None (no changes needed)
        let result = ProtobufDescriptor::normalize_enum_values(&msg_desc, &input);
        assert!(
            result.is_none(),
            "should not allocate when already uppercase"
        );

        let out = roundtrip_json(proto, "Msg", &input)?;
        assert_eq!(out["role"], "SYSTEM");
        assert_eq!(out["text"], "hello");
        Ok(())
    }

    // A Struct holds the caller's own JSON, so its field structure must not be
    // read into it: "null_value" here is user data, not a NullValue enum.
    #[test]
    fn test_normalize_enum_leaves_struct_contents_unchanged() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        import "google/protobuf/struct.proto";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; }
        message Msg { Role role = 1; google.protobuf.Struct data = 2; }
        "#;
        let data = serde_json::json!({
            "fields": {"a": {"null_value": "null_value", "nullValue": "nullValue"}}
        });
        let input = serde_json::json!({"role": "system", "data": data});

        let out = roundtrip_json(proto, "Msg", &input)?;

        assert_eq!(out["role"], "SYSTEM");
        assert_eq!(out["data"], data);
        Ok(())
    }

    #[test]
    fn test_normalize_enum_lowercase_to_uppercase() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; }
        message Msg { Role role = 1; string text = 2; }
        "#;
        let input = serde_json::json!({"role": "system", "text": "hello"});
        let out = roundtrip_json(proto, "Msg", &input)?;
        assert_eq!(out["role"], "SYSTEM");
        assert_eq!(out["text"], "hello");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_mixed_case() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Status { UNKNOWN = 0; PENDING = 1; RUNNING = 2; }
        message Task { Status status = 1; }
        "#;
        let input = serde_json::json!({"status": "pending"});
        let out = roundtrip_json(proto, "Task", &input)?;
        assert_eq!(out["status"], "PENDING");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_camel_case_to_upper_snake() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum TaskStatus { UNKNOWN = 0; RUNNING_FAST = 1; PENDING_REVIEW = 2; HTTP_REQUEST = 3; }
        message Task { TaskStatus status = 1; }
        "#;
        // camelCase → UPPER_SNAKE_CASE
        let input = serde_json::json!({"status": "runningFast"});
        let out = roundtrip_json(proto, "Task", &input)?;
        assert_eq!(out["status"], "RUNNING_FAST");

        // PascalCase → UPPER_SNAKE_CASE
        let input = serde_json::json!({"status": "PendingReview"});
        let out = roundtrip_json(proto, "Task", &input)?;
        assert_eq!(out["status"], "PENDING_REVIEW");

        // Consecutive uppercase acronym
        let input = serde_json::json!({"status": "HTTPRequest"});
        let out = roundtrip_json(proto, "Task", &input)?;
        assert_eq!(out["status"], "HTTP_REQUEST");

        Ok(())
    }

    #[test]
    fn test_normalize_enum_unrecognized_value_passes_through() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Color { NONE = 0; RED = 1; BLUE = 2; }
        message Item { Color color = 1; }
        "#;
        let input = serde_json::json!({"color": "green"});
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Item").unwrap();
        let normalized = ProtobufDescriptor::normalize_enum_values(&msg_desc, &input);
        // "green" cannot be uppercased to a valid value either, so no change
        assert!(normalized.is_none());
        Ok(())
    }

    #[test]
    fn test_normalize_enum_non_enum_fields_not_cloned() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message Msg { string data = 1; bytes payload = 2; int64 count = 3; }
        "#;
        let input = serde_json::json!({"data": "large_string", "count": 42});
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Msg").unwrap();
        let result = ProtobufDescriptor::normalize_enum_values(&msg_desc, &input);
        assert!(result.is_none(), "no enum fields means no allocation");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_nested_message_with_enum() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; ASSISTANT = 3; }
        message Content { string text = 1; }
        message ChatMessage { Role role = 1; Content content = 2; }
        message ChatArgs { repeated ChatMessage messages = 1; string model = 2; }
        "#;
        let input = serde_json::json!({
            "messages": [
                {"role": "system", "content": {"text": "You are helpful."}},
                {"role": "user", "content": {"text": "Hello"}}
            ],
            "model": "gpt-4"
        });
        let out = roundtrip_json(proto, "ChatArgs", &input)?;
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "SYSTEM");
        assert_eq!(messages[0]["content"]["text"], "You are helpful.");
        assert_eq!(messages[1]["role"], "USER");
        assert_eq!(messages[1]["content"]["text"], "Hello");
        assert_eq!(out["model"], "gpt-4");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_deeply_nested_three_levels() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Priority { UNSET = 0; LOW = 1; MEDIUM = 2; HIGH = 3; CRITICAL = 4; }
        enum Status { UNKNOWN = 0; ACTIVE = 1; INACTIVE = 2; }
        message Tag { string key = 1; Priority priority = 2; }
        message Metadata { repeated Tag tags = 1; Status status = 2; }
        message Item { string name = 1; Metadata metadata = 2; }
        message Container { repeated Item items = 1; string title = 2; }
        "#;
        let input = serde_json::json!({
            "items": [
                {
                    "name": "item1",
                    "metadata": {
                        "tags": [
                            {"key": "env", "priority": "high"},
                            {"key": "region", "priority": "LOW"}
                        ],
                        "status": "active"
                    }
                },
                {
                    "name": "item2",
                    "metadata": {
                        "tags": [
                            {"key": "team", "priority": "critical"}
                        ],
                        "status": "inactive"
                    }
                }
            ],
            "title": "my container"
        });
        let out = roundtrip_json(proto, "Container", &input)?;
        let items = out["items"].as_array().unwrap();

        // item1
        let tags0 = items[0]["metadata"]["tags"].as_array().unwrap();
        assert_eq!(tags0[0]["priority"], "HIGH");
        assert_eq!(tags0[1]["priority"], "LOW"); // already uppercase, preserved
        assert_eq!(items[0]["metadata"]["status"], "ACTIVE");

        // item2
        let tags1 = items[1]["metadata"]["tags"].as_array().unwrap();
        assert_eq!(tags1[0]["priority"], "CRITICAL");
        assert_eq!(items[1]["metadata"]["status"], "INACTIVE");

        assert_eq!(out["title"], "my container");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_repeated_enum_field() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Permission { NONE = 0; READ = 1; WRITE = 2; ADMIN = 3; }
        message User { string name = 1; repeated Permission permissions = 2; }
        "#;
        let input = serde_json::json!({
            "name": "alice",
            "permissions": ["read", "WRITE", "admin"]
        });
        let out = roundtrip_json(proto, "User", &input)?;
        let perms = out["permissions"].as_array().unwrap();
        assert_eq!(perms[0], "READ");
        assert_eq!(perms[1], "WRITE");
        assert_eq!(perms[2], "ADMIN");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_partial_mutation_lazy_copy() -> Result<()> {
        // Only the second field needs normalization; first field should be lazily copied
        let proto = r#"
        syntax = "proto3";
        enum Mode { OFF = 0; ON = 1; AUTO = 2; }
        message Config { string name = 1; bytes data = 2; Mode mode = 3; int32 count = 4; }
        "#;
        let input = serde_json::json!({
            "name": "test",
            "data": "AQID",
            "mode": "auto",
            "count": 100
        });
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Config").unwrap();
        let normalized = ProtobufDescriptor::normalize_enum_values(&msg_desc, &input);
        // Should have allocated because "auto" → "AUTO"
        assert!(normalized.is_some());
        let nv = normalized.unwrap();
        assert_eq!(nv["mode"], "AUTO");
        assert_eq!(nv["name"], "test");
        assert_eq!(nv["count"], 100);
        Ok(())
    }

    #[test]
    fn test_normalize_enum_json_value_to_message_lowercase() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; }
        message Msg { Role role = 1; string text = 2; }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Msg").unwrap();
        // json_to_message is a streaming path without normalization;
        // use json_value_to_message for case-insensitive enum handling.
        let json_value = serde_json::json!({"role": "user", "text": "hi"});
        let bytes =
            ProtobufDescriptor::json_value_to_message(msg_desc.clone(), &json_value, true, false)?;
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(bytes))?;
        let out = ProtobufDescriptor::message_to_json_value(&decoded)?;
        assert_eq!(out["role"], "USER");
        assert_eq!(out["text"], "hi");
        Ok(())
    }

    #[test]
    fn test_json_to_message_no_enum_normalization() -> Result<()> {
        // json_to_message uses streaming deserializer and does NOT normalize enums.
        // Lowercase enum values should fail.
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; }
        message Msg { Role role = 1; string text = 2; }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Msg").unwrap();
        let result = ProtobufDescriptor::json_to_message(
            msg_desc,
            r#"{"role": "user", "text": "hi"}"#,
            false,
        );
        assert!(
            result.is_err(),
            "streaming json_to_message should not normalize lowercase enums"
        );
        Ok(())
    }

    #[test]
    fn test_normalize_enum_numeric_value_unchanged() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; }
        message Msg { Role role = 1; }
        "#;
        // Numeric enum values should work without normalization
        let input = serde_json::json!({"role": 2});
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Msg").unwrap();
        let result = ProtobufDescriptor::normalize_enum_values(&msg_desc, &input);
        assert!(
            result.is_none(),
            "numeric enum values need no normalization"
        );

        let out = roundtrip_json(proto, "Msg", &input)?;
        assert_eq!(out["role"], "USER");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_camel_case_field_name() -> Result<()> {
        // Proto field is snake_case but JSON uses camelCase
        let proto = r#"
        syntax = "proto3";
        enum ChatRole { UNSPECIFIED = 0; SYSTEM = 1; USER = 2; }
        message Msg { ChatRole chat_role = 1; string display_name = 2; }
        "#;
        let input = serde_json::json!({"chatRole": "system", "displayName": "bot"});
        let out = roundtrip_json(proto, "Msg", &input)?;
        assert_eq!(out["chatRole"], "SYSTEM");
        assert_eq!(out["displayName"], "bot");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_non_object_input() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Role { UNSPECIFIED = 0; SYSTEM = 1; }
        message Msg { Role role = 1; }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Msg").unwrap();
        // Non-object input returns None
        let result =
            ProtobufDescriptor::normalize_enum_values(&msg_desc, &serde_json::json!("string"));
        assert!(result.is_none());
        let result = ProtobufDescriptor::normalize_enum_values(&msg_desc, &serde_json::json!(123));
        assert!(result.is_none());
        let result = ProtobufDescriptor::normalize_enum_values(&msg_desc, &serde_json::Value::Null);
        assert!(result.is_none());
        Ok(())
    }

    #[test]
    fn test_normalize_enum_map_with_enum_values() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Priority { UNSET = 0; LOW = 1; MEDIUM = 2; HIGH = 3; }
        message Config { map<string, Priority> priorities = 1; string name = 2; }
        "#;
        let input = serde_json::json!({
            "priorities": {"task_a": "high", "task_b": "LOW", "task_c": "medium"},
            "name": "test"
        });
        let out = roundtrip_json(proto, "Config", &input)?;
        let priorities = out["priorities"].as_object().unwrap();
        assert_eq!(priorities["task_a"], "HIGH");
        assert_eq!(priorities["task_b"], "LOW");
        assert_eq!(priorities["task_c"], "MEDIUM");
        assert_eq!(out["name"], "test");
        Ok(())
    }

    #[test]
    fn test_normalize_enum_map_no_change_when_uppercase() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Status { UNKNOWN = 0; ACTIVE = 1; INACTIVE = 2; }
        message Registry { map<string, Status> entries = 1; }
        "#;
        let input = serde_json::json!({"entries": {"a": "ACTIVE", "b": "INACTIVE"}});
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Registry").unwrap();
        let result = ProtobufDescriptor::normalize_enum_values(&msg_desc, &input);
        assert!(
            result.is_none(),
            "no normalization needed for uppercase enum values in map"
        );
        Ok(())
    }

    #[test]
    fn test_message_descriptor_to_json_schema_with_oneof() -> Result<()> {
        // Test case for oneof fields (similar to PythonCommandArgs)
        let proto_string = r#"
        syntax = "proto3";

        message PythonCommandArgs {
            map<string, string> env_vars = 1;

            oneof script {
                string script_content = 2;
                string script_url = 3;
            }

            oneof input_data {
                string data_body = 4;
                string data_url = 5;
            }

            bool with_stderr = 6;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_descriptor = descriptor.get_message_by_name("PythonCommandArgs").unwrap();

        let json_schema = ProtobufDescriptor::message_descriptor_to_json_schema(&msg_descriptor);

        println!(
            "Oneof JSON Schema: {}",
            serde_json::to_string_pretty(&json_schema)?
        );

        let props = json_schema["properties"].as_object().unwrap();

        // Regular fields should exist
        assert!(props.contains_key("envVars"));
        assert!(props.contains_key("withStderr"));

        // Oneof fields should be flattened into properties
        assert!(props.contains_key("scriptContent") || props.contains_key("scriptUrl"));
        assert!(props.contains_key("dataBody") || props.contains_key("dataUrl"));

        Ok(())
    }

    #[test]
    fn test_normalize_enum_map_with_message_containing_enum() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        enum Priority { UNSET = 0; LOW = 1; MEDIUM = 2; HIGH = 3; }
        message TaskInfo { string description = 1; Priority priority = 2; }
        message Project { map<string, TaskInfo> tasks = 1; }
        "#;
        let input = serde_json::json!({
            "tasks": {
                "task_a": {"description": "Do something", "priority": "high"},
                "task_b": {"description": "Do other", "priority": "LOW"}
            }
        });
        let out = roundtrip_json(proto, "Project", &input)?;
        let tasks = out["tasks"].as_object().unwrap();
        assert_eq!(tasks["task_a"]["priority"], "HIGH");
        assert_eq!(tasks["task_a"]["description"], "Do something");
        assert_eq!(tasks["task_b"]["priority"], "LOW");
        assert_eq!(tasks["task_b"]["description"], "Do other");
        Ok(())
    }

    #[test]
    fn test_json_to_message_unknown_field_rejected() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message Simple { string name = 1; }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Simple").unwrap();
        // json_to_message delegates with ignore_unknown_fields=false, so unknown fields cause error
        let json_str = r#"{"name": "test", "nonExistent": "value"}"#;
        let result = ProtobufDescriptor::json_to_message(msg_desc, json_str, false);
        assert!(result.is_err(), "unknown fields should be rejected");
        Ok(())
    }

    #[test]
    fn test_json_value_to_message_unknown_field_ignored() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message Simple { string name = 1; }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Simple").unwrap();
        let input = serde_json::json!({"name": "test", "nonExistent": "value"});
        // With ignore_unknown_fields=true, unknown fields are silently ignored
        let result =
            ProtobufDescriptor::json_value_to_message(msg_desc.clone(), &input, true, true);
        assert!(result.is_ok());
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(result?))?;
        let out = ProtobufDescriptor::message_to_json_value(&decoded)?;
        assert_eq!(out["name"], "test");
        Ok(())
    }

    #[test]
    fn test_json_to_message_empty_object() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message Simple { string name = 1; int32 count = 2; }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("Simple").unwrap();
        // Empty object should parse successfully
        let bytes = ProtobufDescriptor::json_to_message(msg_desc.clone(), "{}", false)?;
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(bytes))?;
        // Proto3 default values are omitted in JSON serialization
        assert_eq!(
            decoded.get_field_by_name("name").unwrap().as_str().unwrap(),
            ""
        );
        assert_eq!(
            decoded
                .get_field_by_name("count")
                .unwrap()
                .as_i32()
                .unwrap(),
            0
        );
        Ok(())
    }

    #[test]
    fn test_json_value_to_message_empty_array_in_repeated() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message ListMsg { repeated string items = 1; }
        "#;
        let input = serde_json::json!({"items": []});
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("ListMsg").unwrap();
        let bytes =
            ProtobufDescriptor::json_value_to_message(msg_desc.clone(), &input, false, true)?;
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(bytes))?;
        // Empty repeated field should have no elements
        let items = decoded.get_field_by_name("items").unwrap();
        assert_eq!(items.as_list().unwrap().len(), 0);
        Ok(())
    }

    /// Pin proto3 JSON-mapping behaviour: int64 fields MUST accept JSON
    /// string inputs (in addition to integer inputs) without precision
    /// loss, even for snowflake-sized values that exceed JS safe-integer
    /// range (2^53-1). Downstream RAG workflows pass int64 IDs as decimal
    /// strings end-to-end to avoid silent rounding by JS / function-calling
    /// clients; if a future prost-reflect upgrade or a misuse of
    /// `serde_json::Number` ever stops accepting strings here, every RAG
    /// tool call that round-trips a snowflake breaks. This test catches
    /// that regression at the lowest layer.
    #[test]
    fn test_json_to_message_accepts_int64_as_string_without_precision_loss() -> Result<()> {
        let proto_string = r#"
        syntax = "proto3";

        message SnowflakeRequest {
            int64 memory_id = 1;
            int64 thread_id = 2;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto_string)?;
        let msg_desc = descriptor.get_message_by_name("SnowflakeRequest").unwrap();

        // 7444174660348207020 > 2^53-1 (9007199254740991): a JS-number
        // round-trip would clamp the trailing digits.
        let json = r#"{"memoryId": "7444174660348207020", "threadId": "7444174660348207024"}"#;
        let bytes = ProtobufDescriptor::json_to_message(msg_desc.clone(), json, true)?;
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(bytes))?;

        assert_eq!(
            decoded
                .get_field_by_name("memory_id")
                .unwrap()
                .as_i64()
                .unwrap(),
            7444174660348207020_i64,
            "string-encoded int64 must round-trip with full precision"
        );
        assert_eq!(
            decoded
                .get_field_by_name("thread_id")
                .unwrap()
                .as_i64()
                .unwrap(),
            7444174660348207024_i64,
        );
        Ok(())
    }

    #[test]
    fn test_remap_oneof_group_name_to_field() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message GrpcArgs {
            optional string method = 1;
            oneof request {
                bytes body = 2;
                string json_body = 3;
            }
            optional uint32 timeout = 5;
            optional bool as_json = 6;
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("GrpcArgs").unwrap();

        // "request" (oneof group name) with a string value should be remapped to "jsonBody"
        let input = serde_json::json!({
            "method": "/test.Service/Method",
            "request": "{\"key\":\"value\"}",
            "timeout": 5000,
            "asJson": true
        });

        let bytes =
            ProtobufDescriptor::json_value_to_message(msg_desc.clone(), &input, true, true)?;
        let decoded = DynamicMessage::decode(msg_desc.clone(), Cursor::new(bytes))?;

        assert_eq!(
            decoded
                .get_field_by_name("method")
                .unwrap()
                .as_str()
                .unwrap(),
            "/test.Service/Method"
        );
        assert_eq!(
            decoded
                .get_field_by_name("json_body")
                .unwrap()
                .as_str()
                .unwrap(),
            "{\"key\":\"value\"}"
        );
        assert_eq!(
            decoded
                .get_field_by_name("timeout")
                .unwrap()
                .as_u32()
                .unwrap(),
            5000
        );
        assert!(
            decoded
                .get_field_by_name("as_json")
                .unwrap()
                .as_bool()
                .unwrap()
        );

        Ok(())
    }

    #[test]
    fn test_remap_oneof_no_change_when_field_name_used() -> Result<()> {
        let proto = r#"
        syntax = "proto3";
        message GrpcArgs {
            optional string method = 1;
            oneof request {
                bytes body = 2;
                string json_body = 3;
            }
        }
        "#;
        let descriptor = ProtobufDescriptor::new(proto)?;
        let msg_desc = descriptor.get_message_by_name("GrpcArgs").unwrap();

        // Using actual field name "jsonBody" should work without remapping.
        let input = serde_json::json!({
            "method": "/test.Service/Method",
            "jsonBody": "{\"key\":\"value\"}"
        });

        let bytes =
            ProtobufDescriptor::json_value_to_message(msg_desc.clone(), &input, true, true)?;
        let decoded = DynamicMessage::decode(msg_desc, Cursor::new(bytes))?;

        assert_eq!(
            decoded
                .get_field_by_name("json_body")
                .unwrap()
                .as_str()
                .unwrap(),
            "{\"key\":\"value\"}"
        );

        Ok(())
    }
}
