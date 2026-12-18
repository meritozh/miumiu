use crate::context::storage::*;
use crate::context::*;
use crate::memory::ScopedMemory;
use crate::{OperationId, RecordState, Scope, TemporalFacts};
use serde_json::Value;
use std::collections::BTreeMap;

impl ScopedMemory<'_> {
    pub fn define_type(
        &self,
        operation: OperationId,
        definition: TypeDefinition,
    ) -> ContextResult<WriteReceipt> {
        let _guard = self.records.db.write_lock.lock();
        self.validate_definition(&definition)?;
        let digest = self.records.digest("define-type", &definition)?;
        if let Some(receipt) = self.records.replay(operation, digest)? {
            return Ok(receipt);
        }
        let key = name_key(
            TAG_TYPE_NAME,
            &self.records.access.owner,
            &definition.scope,
            &definition.name,
        )?;
        if let Some(record) = self.records.get_meta::<ContextRef>(&key)? {
            let header = self.records.head_locked(&record)?;
            if self.type_definition_locked(&header.pin)? != definition {
                return Err(ContextError::TypeConflict(definition.name));
            }
            return self.records.commit_operation(
                self.records.db.durable_batch(),
                operation,
                digest,
                WriteReceipt {
                    pin: header.pin,
                    history_sequence: None,
                },
            );
        }
        let pin = self.records.fresh_pin(RecordKind::Type);
        let bytes = encode(&definition)?;
        let header = self.records.build_header(
            pin.clone(),
            definition.scope,
            None,
            Vec::new(),
            InformationKind::Observation,
            TemporalFacts::observed_at(crate::now_ms()),
            bytes.len() as u64,
            self.records.content_digest(&bytes),
            None,
            None,
            None,
        );
        let mut batch = self.records.db.durable_batch();
        self.records.put_payload(&mut batch, &pin, &bytes);
        self.records.put_header(&mut batch, &header)?;
        batch.insert(&self.records.parts.meta, key, encode(&pin.record)?);
        self.records.commit_operation(
            batch,
            operation,
            digest,
            WriteReceipt {
                pin,
                history_sequence: None,
            },
        )
    }

    pub fn find_type(
        &self,
        scope: &Scope,
        name: &str,
    ) -> ContextResult<Option<(RecordPin, TypeDefinition)>> {
        let _guard = self.records.db.write_lock.lock();
        self.records.check_scope(scope)?;
        validate_name(name, "type name")?;
        let Some(reference) = self.records.get_meta(&name_key(
            TAG_TYPE_NAME,
            &self.records.access.owner,
            scope,
            name,
        )?)?
        else {
            return Ok(None);
        };
        let header = self.records.head_locked(&reference)?;
        Ok(Some((
            header.pin.clone(),
            self.type_definition_locked(&header.pin)?,
        )))
    }

    pub fn list_types(&self, limit: usize, after: Option<&ContextRef>) -> ContextResult<TypePage> {
        let _guard = self.records.db.write_lock.lock();
        let (definitions, next) =
            self.records
                .paginate_kind(RecordKind::Type, limit, after, "type", |header| {
                    Ok(Some((
                        header.pin.clone(),
                        self.type_definition_locked(&header.pin)?,
                    )))
                })?;
        Ok(TypePage { definitions, next })
    }

    pub(crate) fn type_definition_locked(&self, pin: &RecordPin) -> ContextResult<TypeDefinition> {
        if pin.record.kind != RecordKind::Type {
            return Err(ContextError::InvalidInput(
                "expected a type reference".into(),
            ));
        }
        let header = self.records.header_locked(pin)?;
        if header.state != RecordState::Active {
            return Err(ContextError::Unavailable(pin.record.clone()));
        }
        decode(&self.records.small_payload_locked(&header)?)
    }

    pub(crate) fn validate_property_map(
        &self,
        properties: &BTreeMap<String, PropertyDefinition>,
    ) -> ContextResult<()> {
        if properties.len() > 128 {
            return Err(ContextError::InvalidInput(
                "type definition exceeds its size bound".into(),
            ));
        }
        for (name, property) in properties {
            validate_name(name, "property name")?;
            self.validate_property_type(&property.value_type, 0)?;
        }
        Ok(())
    }

    pub(crate) fn validate_definition(&self, definition: &TypeDefinition) -> ContextResult<()> {
        self.records.check_scope(&definition.scope)?;
        validate_name(&definition.name, "type name")?;
        if encode(definition)?.len() > MAX_RECORD_BYTES {
            return Err(ContextError::InvalidInput(
                "type definition exceeds its size bound".into(),
            ));
        }
        self.validate_property_map(&definition.properties)?;
        if let TypeKind::Relation {
            from_types,
            to_types,
        } = &definition.kind
        {
            if from_types.len() > 64 || to_types.len() > 64 {
                return Err(ContextError::InvalidInput(
                    "too many relation endpoint types".into(),
                ));
            }
            for reference in from_types.iter().chain(to_types) {
                self.validate_object_type_ref(reference)?;
            }
        }
        Ok(())
    }

    fn validate_property_type(&self, kind: &PropertyType, depth: usize) -> ContextResult<()> {
        if depth > 1 {
            return Err(ContextError::InvalidInput(
                "nested property lists are not supported".into(),
            ));
        }
        match kind {
            PropertyType::Reference {
                target_type: Some(reference),
            } => self.validate_object_type_ref(reference),
            PropertyType::List { element } => self.validate_property_type(element, depth + 1),
            _ => Ok(()),
        }
    }

    fn validate_object_type_ref(&self, reference: &ContextRef) -> ContextResult<()> {
        let header = self.records.head_locked(reference)?;
        if !matches!(
            self.type_definition_locked(&header.pin)?.kind,
            TypeKind::Object
        ) {
            return Err(ContextError::InvalidInput(
                "relation and reference targets require object types".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_properties(
        &self,
        definition: &TypeDefinition,
        properties: &Properties,
        scope: &Scope,
    ) -> ContextResult<()> {
        if encode(properties)?.len() > MAX_RECORD_BYTES {
            return Err(ContextError::InvalidInput(
                "structured context exceeds 128 KiB; retain large originals in history".into(),
            ));
        }
        for (name, property) in &definition.properties {
            match properties.get(name) {
                Some(value) => self.validate_value(&property.value_type, value, scope)?,
                None if property.required => {
                    return Err(ContextError::InvalidInput(format!(
                        "required property missing: {name}"
                    )))
                }
                None => {}
            }
        }
        if properties
            .keys()
            .any(|key| !definition.properties.contains_key(key))
        {
            return Err(ContextError::InvalidInput("unknown property".into()));
        }
        Ok(())
    }

    pub(crate) fn validate_value(
        &self,
        kind: &PropertyType,
        value: &Value,
        scope: &Scope,
    ) -> ContextResult<()> {
        let valid = match kind {
            PropertyType::Text => value.is_string(),
            PropertyType::Boolean => value.is_boolean(),
            PropertyType::Integer | PropertyType::Timestamp => value.as_i64().is_some(),
            PropertyType::Number => value.as_f64().is_some_and(f64::is_finite),
            PropertyType::Reference { target_type } => {
                let pin: RecordPin = serde_json::from_value(value.clone()).map_err(|_| {
                    ContextError::InvalidInput(
                        "reference property needs a versioned record reference".into(),
                    )
                })?;
                if pin.record.kind == RecordKind::Memory {
                    return Err(ContextError::InvalidInput(
                        "a reference property cannot point at a memory".into(),
                    ));
                }
                let header = self.records.header_locked(&pin)?;
                if header.scope != *scope && header.scope != Scope::Personal {
                    return Err(ContextError::AccessDenied);
                }
                if !self.records.available_locked(&pin, true)? {
                    return Err(ContextError::Unavailable(pin.record));
                }
                target_type.as_ref().is_none_or(|expected| {
                    header
                        .type_pin
                        .as_ref()
                        .is_some_and(|actual| actual.record == *expected)
                })
            }
            PropertyType::List { element } => {
                let values = value.as_array().ok_or_else(|| {
                    ContextError::InvalidInput("list property needs an array".into())
                })?;
                if values.len() > 1024 {
                    return Err(ContextError::InvalidInput(
                        "property list exceeds 1024 items".into(),
                    ));
                }
                for value in values {
                    self.validate_value(element, value, scope)?;
                }
                true
            }
        };
        if !valid {
            return Err(ContextError::InvalidInput(
                "property does not match its declared type".into(),
            ));
        }
        Ok(())
    }
}
