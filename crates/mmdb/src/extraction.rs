//! Atomic, source-backed object and relation writes. A batch validates against
//! one committed view, then publishes its catalogue, projections and receipt together.
use crate::context::storage::{decode, encode, owner_key, segment};
use crate::context::{
    ContextError, ContextRef, ContextResult, ContextStore, Endpoints, InformationKind, ObjectInput,
    Properties, PropertyDefinition, PropertyType, RecordBody, RecordKind, RecordPin, RelationInput,
    TypeDefinition, TypeKind, WriteReceipt,
};
use crate::native_memory::{OperationId, Scope, TemporalFacts};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use ulid::Ulid;

/// Hard cap on the number of object + relation operations in one transaction.
pub const MAX_BATCH_SIZE: usize = 256;

/// One unit of work inside an extraction transaction.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ExtractionOp {
    /// Full single-write inputs, including information identity, validity and exact source pins.
    SaveObject {
        expected: Option<RecordPin>,
        input: ObjectInput,
    },
    SaveRelation {
        expected: Option<RecordPin>,
        input: RelationInput,
    },
    CreateObject {
        type_ref: RecordPin,
        properties: Properties,
        sources: Vec<RecordPin>,
    },
    ReviseObject {
        expected: RecordPin,
        properties: Properties,
        sources: Vec<RecordPin>,
    },
    CreateRelation {
        relation_type: String,
        from: ContextRef,
        to: ContextRef,
        weight: f32,
        evidence: Vec<Ulid>,
        sources: Vec<RecordPin>,
    },
    ReviseRelation {
        expected: RecordPin,
        weight: Option<f32>,
        evidence: Option<Vec<Ulid>>,
        sources: Vec<RecordPin>,
    },
}

impl<'de> Deserialize<'de> for ExtractionOp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct SaveObjectFields {
            expected: Option<RecordPin>,
            input: ObjectInput,
        }
        #[derive(Deserialize)]
        struct SaveRelationFields {
            expected: Option<RecordPin>,
            input: RelationInput,
        }
        #[derive(Deserialize)]
        struct CreateObjectFields {
            type_ref: RecordPin,
            properties: Properties,
            sources: Vec<RecordPin>,
        }
        #[derive(Deserialize)]
        struct ReviseObjectFields {
            expected: RecordPin,
            properties: Properties,
            sources: Vec<RecordPin>,
        }
        #[derive(Deserialize)]
        struct CreateRelationFields {
            relation_type: String,
            from: ContextRef,
            to: ContextRef,
            weight: f32,
            evidence: Vec<Ulid>,
            sources: Vec<RecordPin>,
        }
        #[derive(Deserialize)]
        struct ReviseRelationFields {
            expected: RecordPin,
            weight: Option<f32>,
            evidence: Option<Vec<Ulid>>,
            sources: Vec<RecordPin>,
        }

        let (op, map) = crate::recall::deserialize_tagged_object(deserializer, "op")?;
        match op.as_str() {
            "save_object" => {
                let fields: SaveObjectFields = crate::recall::from_tagged_map(map)?;
                Ok(Self::SaveObject {
                    expected: fields.expected,
                    input: fields.input,
                })
            }
            "save_relation" => {
                let fields: SaveRelationFields = crate::recall::from_tagged_map(map)?;
                Ok(Self::SaveRelation {
                    expected: fields.expected,
                    input: fields.input,
                })
            }
            "create_object" => {
                let fields: CreateObjectFields = crate::recall::from_tagged_map(map)?;
                Ok(Self::CreateObject {
                    type_ref: fields.type_ref,
                    properties: fields.properties,
                    sources: fields.sources,
                })
            }
            "revise_object" => {
                let fields: ReviseObjectFields = crate::recall::from_tagged_map(map)?;
                Ok(Self::ReviseObject {
                    expected: fields.expected,
                    properties: fields.properties,
                    sources: fields.sources,
                })
            }
            "create_relation" => {
                let fields: CreateRelationFields = crate::recall::from_tagged_map(map)?;
                Ok(Self::CreateRelation {
                    relation_type: fields.relation_type,
                    from: fields.from,
                    to: fields.to,
                    weight: fields.weight,
                    evidence: fields.evidence,
                    sources: fields.sources,
                })
            }
            "revise_relation" => {
                let fields: ReviseRelationFields = crate::recall::from_tagged_map(map)?;
                Ok(Self::ReviseRelation {
                    expected: fields.expected,
                    weight: fields.weight,
                    evidence: fields.evidence,
                    sources: fields.sources,
                })
            }
            other => Err(serde::de::Error::unknown_variant(
                other,
                &[
                    "save_object",
                    "save_relation",
                    "create_object",
                    "revise_object",
                    "create_relation",
                    "revise_relation",
                ],
            )),
        }
    }
}

/// Outcome of an extraction transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionReceipt {
    pub operation_id: Ulid,
    pub created_objects: Vec<RecordPin>,
    pub revised_objects: Vec<RecordPin>,
    pub created_relations: Vec<RecordPin>,
    pub revised_relations: Vec<RecordPin>,
    /// True when this result was served from the memoised completed receipt.
    pub replayed: bool,
}

fn extraction_key(owner: &str, operation_id: Ulid) -> Vec<u8> {
    let mut key = owner_key(owner);
    segment(&mut key, operation_id.0.to_be_bytes().as_slice());
    key
}

impl ContextStore<'_> {
    pub fn extraction_receipt(
        &self,
        operation_id: Ulid,
    ) -> ContextResult<Option<ExtractionReceipt>> {
        let _guard = self.db.lock_write();
        self.extraction_receipt_locked(operation_id)
    }

    fn extraction_receipt_locked(
        &self,
        operation_id: Ulid,
    ) -> ContextResult<Option<ExtractionReceipt>> {
        let key = extraction_key(&self.access.owner, operation_id);
        let Some(bytes) = self.parts.extraction_receipts.get(key)? else {
            return Ok(None);
        };
        let receipt: ExtractionReceipt = decode(&bytes)?;
        for pin in receipt
            .created_objects
            .iter()
            .chain(&receipt.revised_objects)
            .chain(&receipt.created_relations)
            .chain(&receipt.revised_relations)
        {
            self.header_locked(pin)?;
        }
        Ok(Some(receipt))
    }

    pub async fn extraction_transaction(
        &self,
        operation_id: Ulid,
        ops: Vec<ExtractionOp>,
    ) -> ContextResult<ExtractionReceipt> {
        if ops.is_empty() || ops.len() > MAX_BATCH_SIZE {
            return Err(ContextError::InvalidInput(format!(
                "extraction needs 1..={MAX_BATCH_SIZE} operations"
            )));
        }
        let _guard = self.db.lock_write();
        let op = OperationId(operation_id);
        let digest = self.digest("context-extraction", &ops)?;
        let recorded = self.replay(op, digest)?;
        if let Some(mut receipt) = self.extraction_receipt_locked(operation_id)? {
            // Old receipts have no request digest. They remain queryable, but cannot prove replay equality.
            if recorded.is_none() {
                return Err(ContextError::IdempotencyConflict);
            }
            receipt.replayed = true;
            return Ok(receipt);
        }
        if recorded.is_some() {
            return Err(ContextError::Corrupt("missing extraction receipt".into()));
        }
        let mut batch = self.db.durable_batch();
        let mut types = BTreeMap::new();
        let mut revised = BTreeSet::new();
        for command in &ops {
            let expected = match command {
                ExtractionOp::SaveObject { expected, .. }
                | ExtractionOp::SaveRelation { expected, .. } => expected.as_ref(),
                ExtractionOp::ReviseObject { expected, .. }
                | ExtractionOp::ReviseRelation { expected, .. } => Some(expected),
                _ => None,
            };
            if let Some(pin) = expected {
                if !revised.insert(pin.record.clone()) {
                    return Err(ContextError::InvalidInput(
                        "a batch can revise each record once".into(),
                    ));
                }
            }
        }
        let revising: Vec<_> = revised.iter().collect();
        let mut receipt = ExtractionReceipt {
            operation_id,
            created_objects: vec![],
            revised_objects: vec![],
            created_relations: vec![],
            revised_relations: vec![],
            replayed: false,
        };
        let mut first = None;
        for command in ops {
            let (expected, input, endpoints, definition) =
                self.extraction_input(&mut batch, &mut types, command)?;
            let revisions = expected.is_some();
            let pin = self.stage_data(
                &mut batch,
                expected.as_ref(),
                input,
                endpoints,
                &definition,
                &revising,
            )?;
            let outputs = match (pin.record.kind, revisions) {
                (RecordKind::Object, false) => &mut receipt.created_objects,
                (RecordKind::Object, true) => &mut receipt.revised_objects,
                (RecordKind::Relation, false) => &mut receipt.created_relations,
                (RecordKind::Relation, true) => &mut receipt.revised_relations,
                _ => unreachable!("stage_data only writes objects and relations"),
            };
            first.get_or_insert_with(|| pin.clone());
            outputs.push(pin);
        }
        let key = extraction_key(&self.access.owner, operation_id);
        batch.insert(
            &self.parts.extraction_receipts,
            key.clone(),
            encode(&receipt)?,
        );
        batch.remove(&self.parts.extraction_incomplete, key);
        self.commit_operation(
            batch,
            op,
            digest,
            WriteReceipt {
                pin: first.expect("nonempty batch"),
                history_sequence: None,
            },
        )?;
        Ok(receipt)
    }

    fn extraction_input(
        &self,
        batch: &mut fjall::Batch,
        types: &mut BTreeMap<String, (RecordPin, TypeDefinition)>,
        command: ExtractionOp,
    ) -> ContextResult<(
        Option<RecordPin>,
        ObjectInput,
        Option<Endpoints>,
        TypeDefinition,
    )> {
        let observed = |type_pin, scope, properties, sources| ObjectInput {
            type_pin,
            scope,
            properties,
            sources,
            information: InformationKind::Observation,
            temporal: TemporalFacts::observed_at(crate::now_ms()),
        };
        match command {
            ExtractionOp::SaveObject { expected, input } => {
                let definition = self.type_definition_locked(&input.type_pin)?;
                Ok((expected, input, None, definition))
            }
            ExtractionOp::SaveRelation { expected, input } => {
                let definition = self.type_definition_locked(&input.type_pin)?;
                let (data, endpoints) = input.into_data();
                Ok((expected, data, Some(endpoints), definition))
            }
            ExtractionOp::CreateObject {
                type_ref,
                properties,
                sources,
            } => {
                let definition = self.type_definition_locked(&type_ref)?;
                Ok((
                    None,
                    observed(type_ref, definition.scope.clone(), properties, sources),
                    None,
                    definition,
                ))
            }
            ExtractionOp::CreateRelation {
                relation_type,
                from,
                to,
                weight,
                evidence,
                sources,
            } => {
                check_evidence(&evidence, &sources)?;
                let (pin, definition) = if let Some(staged) = types.get(&relation_type) {
                    staged.clone()
                } else if let Some(existing) =
                    self.find_type_locked(&Scope::Personal, &relation_type)?
                {
                    existing
                } else {
                    let definition = TypeDefinition {
                        name: relation_type.clone(),
                        scope: Scope::Personal,
                        kind: TypeKind::Relation {
                            from_types: vec![],
                            to_types: vec![],
                        },
                        properties: BTreeMap::from([(
                            "weight".into(),
                            PropertyDefinition {
                                value_type: PropertyType::Number,
                                required: false,
                            },
                        )]),
                    };
                    let pin = self.fresh_pin(RecordKind::Type);
                    self.stage_type(batch, &pin, &definition)?;
                    types.insert(relation_type, (pin.clone(), definition.clone()));
                    (pin, definition)
                };
                let props = BTreeMap::from([("weight".into(), serde_json::json!(weight))]);
                Ok((
                    None,
                    observed(pin, definition.scope.clone(), props, sources),
                    Some(Endpoints { from, to }),
                    definition,
                ))
            }
            ExtractionOp::ReviseObject {
                expected,
                properties,
                sources,
            } => {
                let header = self.header_locked(&expected)?;
                let pin = header
                    .type_pin
                    .ok_or_else(|| ContextError::InvalidInput("missing object type".into()))?;
                let definition = self.type_definition_locked(&pin)?;
                let input = ObjectInput {
                    type_pin: pin,
                    scope: header.scope,
                    properties,
                    sources,
                    information: header.information,
                    temporal: header.temporal,
                };
                Ok((Some(expected), input, None, definition))
            }
            ExtractionOp::ReviseRelation {
                expected,
                weight,
                evidence,
                sources,
            } => {
                check_evidence(evidence.as_deref().unwrap_or_default(), &sources)?;
                let record = self.read_locked(&expected)?;
                let header = record.header;
                let RecordBody::Relation(mut properties) = record.body else {
                    return Err(ContextError::InvalidInput("expected a relation".into()));
                };
                if let Some(weight) = weight {
                    properties.insert("weight".into(), serde_json::json!(weight));
                }
                let pin = header
                    .type_pin
                    .ok_or_else(|| ContextError::InvalidInput("missing relation type".into()))?;
                let definition = self.type_definition_locked(&pin)?;
                let input = ObjectInput {
                    type_pin: pin,
                    scope: header.scope,
                    properties,
                    sources,
                    information: header.information,
                    temporal: header.temporal,
                };
                Ok((Some(expected), input, header.endpoints, definition))
            }
        }
    }
}

fn check_evidence(evidence: &[Ulid], sources: &[RecordPin]) -> ContextResult<()> {
    if evidence
        .iter()
        .any(|id| !sources.iter().any(|pin| pin.record.id == *id))
    {
        return Err(ContextError::InvalidInput(
            "each evidence id needs an exact source pin".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_memory::EraId;

    fn sample_ref(kind: RecordKind) -> ContextRef {
        ContextRef {
            era: EraId(Ulid::new()),
            owner: "owner".into(),
            kind,
            id: Ulid::new(),
        }
    }

    #[test]
    fn extraction_op_json_roundtrip_with_floats() {
        let create = ExtractionOp::CreateRelation {
            relation_type: "supports".into(),
            from: sample_ref(RecordKind::Object),
            to: sample_ref(RecordKind::Object),
            weight: 0.75,
            evidence: vec![Ulid::new()],
            sources: vec![],
        };
        let revise = ExtractionOp::ReviseRelation {
            expected: RecordPin {
                record: sample_ref(RecordKind::Relation),
                revision: 3,
            },
            weight: Some(0.25),
            evidence: None,
            sources: vec![],
        };

        let create_bytes = serde_json::to_vec(&create).unwrap();
        let revise_bytes = serde_json::to_vec(&revise).unwrap();
        match serde_json::from_slice::<ExtractionOp>(&create_bytes).unwrap() {
            ExtractionOp::CreateRelation {
                relation_type,
                weight,
                ..
            } => {
                assert_eq!(relation_type, "supports");
                assert!((weight - 0.75).abs() < 1e-6);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        match serde_json::from_slice::<ExtractionOp>(&revise_bytes).unwrap() {
            ExtractionOp::ReviseRelation { weight, .. } => {
                assert!((weight.unwrap() - 0.25).abs() < 1e-6);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}
