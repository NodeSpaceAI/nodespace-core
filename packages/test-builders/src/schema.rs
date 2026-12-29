use nodespace_types::{
    EnumValue, Node, NodeReference, SchemaField, SchemaFieldType, SchemaNode,
    SchemaProtectionLevel, SchemaRelationship,
};

use crate::NodeBuilder;

/// Builds a [`SchemaField`]: a `text` field that is not required, not
/// indexed and not local-only, until a setter says otherwise.
#[derive(Debug, Clone)]
pub struct SchemaFieldBuilder {
    name: String,
    friendly_name: String,
    field_type: SchemaFieldType,
    protection: SchemaProtectionLevel,
    core_values: Option<Vec<EnumValue>>,
    user_values: Option<Vec<EnumValue>>,
    indexed: bool,
    required: Option<bool>,
    extensible: Option<bool>,
    default: Option<serde_json::Value>,
    description: Option<String>,
    item_type: Option<SchemaFieldType>,
    fields: Option<Vec<SchemaField>>,
    item_fields: Option<Vec<SchemaField>>,
    unique: Option<bool>,
    unique_case_insensitive: Option<bool>,
    local_only: bool,
}

impl SchemaFieldBuilder {
    pub fn new(name: impl Into<String>, field_type: SchemaFieldType) -> Self {
        Self {
            name: name.into(),
            friendly_name: String::new(),
            field_type,
            protection: SchemaProtectionLevel::default(),
            core_values: None,
            user_values: None,
            indexed: false,
            required: None,
            extensible: None,
            default: None,
            description: None,
            item_type: None,
            fields: None,
            item_fields: None,
            unique: None,
            unique_case_insensitive: None,
            local_only: false,
        }
    }

    pub fn text(name: impl Into<String>) -> Self {
        Self::new(name, SchemaFieldType::Text)
    }

    pub fn friendly_name(mut self, friendly_name: impl Into<String>) -> Self {
        self.friendly_name = friendly_name.into();
        self
    }

    pub fn protection(mut self, protection: SchemaProtectionLevel) -> Self {
        self.protection = protection;
        self
    }

    pub fn core_values(mut self, values: Vec<EnumValue>) -> Self {
        self.core_values = Some(values);
        self
    }

    pub fn user_values(mut self, values: Vec<EnumValue>) -> Self {
        self.user_values = Some(values);
        self
    }

    pub fn indexed(mut self, indexed: bool) -> Self {
        self.indexed = indexed;
        self
    }

    pub fn required(mut self, required: bool) -> Self {
        self.required = Some(required);
        self
    }

    pub fn extensible(mut self, extensible: bool) -> Self {
        self.extensible = Some(extensible);
        self
    }

    pub fn default_value(mut self, value: serde_json::Value) -> Self {
        self.default = Some(value);
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn item_type(mut self, item_type: SchemaFieldType) -> Self {
        self.item_type = Some(item_type);
        self
    }

    pub fn fields(mut self, fields: Vec<SchemaField>) -> Self {
        self.fields = Some(fields);
        self
    }

    pub fn item_fields(mut self, fields: Vec<SchemaField>) -> Self {
        self.item_fields = Some(fields);
        self
    }

    pub fn unique(mut self, unique: bool) -> Self {
        self.unique = Some(unique);
        self
    }

    pub fn unique_case_insensitive(mut self, on: bool) -> Self {
        self.unique_case_insensitive = Some(on);
        self
    }

    pub fn local_only(mut self, local_only: bool) -> Self {
        self.local_only = local_only;
        self
    }

    pub fn build(self) -> SchemaField {
        SchemaField {
            name: self.name,
            friendly_name: self.friendly_name,
            field_type: self.field_type,
            protection: self.protection,
            core_values: self.core_values,
            user_values: self.user_values,
            indexed: self.indexed,
            required: self.required,
            extensible: self.extensible,
            default: self.default,
            description: self.description,
            item_type: self.item_type,
            fields: self.fields,
            item_fields: self.item_fields,
            unique: self.unique,
            unique_case_insensitive: self.unique_case_insensitive,
            local_only: self.local_only,
        }
    }
}

/// Builds a [`SchemaNode`]: a user-defined type with nothing declared, id
/// `id` and display name `name`.
#[derive(Debug, Clone)]
pub struct SchemaNodeBuilder {
    envelope: Node,
    is_core: bool,
    is_abstract: bool,
    extends: Option<String>,
    fields: Vec<SchemaField>,
    custom_fields: Vec<SchemaField>,
    relationships: Vec<SchemaRelationship>,
    title_template: Option<String>,
    schema_version: u32,
    mentions: Vec<String>,
    mentioned_in: Vec<NodeReference>,
}

impl SchemaNodeBuilder {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            envelope: NodeBuilder::new("schema")
                .id(id)
                .content(name)
                .properties(serde_json::json!({}))
                .build(),
            is_core: false,
            is_abstract: false,
            extends: None,
            fields: Vec::new(),
            custom_fields: Vec::new(),
            relationships: Vec::new(),
            title_template: None,
            schema_version: 1,
            mentions: Vec::new(),
            mentioned_in: Vec::new(),
        }
    }

    pub fn core(mut self, is_core: bool) -> Self {
        self.is_core = is_core;
        self
    }

    pub fn abstract_type(mut self, is_abstract: bool) -> Self {
        self.is_abstract = is_abstract;
        self
    }

    pub fn extends(mut self, parent_id: impl Into<String>) -> Self {
        self.extends = Some(parent_id.into());
        self
    }

    pub fn field(mut self, field: SchemaField) -> Self {
        self.fields.push(field);
        self
    }

    pub fn fields(mut self, fields: Vec<SchemaField>) -> Self {
        self.fields = fields;
        self
    }

    pub fn custom_fields(mut self, fields: Vec<SchemaField>) -> Self {
        self.custom_fields = fields;
        self
    }

    pub fn relationships(mut self, relationships: Vec<SchemaRelationship>) -> Self {
        self.relationships = relationships;
        self
    }

    pub fn title_template(mut self, template: impl Into<String>) -> Self {
        self.title_template = Some(template.into());
        self
    }

    pub fn schema_version(mut self, version: u32) -> Self {
        self.schema_version = version;
        self
    }

    pub fn mentions(mut self, mentions: Vec<String>) -> Self {
        self.mentions = mentions;
        self
    }

    pub fn mentioned_in(mut self, mentioned_in: Vec<NodeReference>) -> Self {
        self.mentioned_in = mentioned_in;
        self
    }

    pub fn build(mut self) -> SchemaNode {
        self.envelope.mentions = self.mentions;
        self.envelope.mentioned_in = self.mentioned_in;
        SchemaNode {
            envelope: self.envelope,
            is_core: self.is_core,
            is_abstract: self.is_abstract,
            extends: self.extends,
            children: Default::default(),
            parent: Default::default(),
            schema_version: self.schema_version,
            fields: self.fields,
            custom_fields: self.custom_fields,
            relationships: self.relationships,
            title_template: self.title_template,
            properties_header_summary_template: None,
            context_paths: Vec::new(),
        }
    }
}
