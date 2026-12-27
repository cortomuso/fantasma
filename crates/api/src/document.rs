//! What the `OpenAPI` document says that utoipa cannot say on the types.

use std::collections::{BTreeMap, BTreeSet};

use utoipa::openapi::schema::{AdditionalProperties, Object, OneOf, Schema, Type};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{Discriminator, ObjectBuilder, OneOfBuilder, OpenApi, Ref, RefOr};
use utoipa::{PartialSchema, ToSchema};

type Schemas = BTreeMap<String, RefOr<Schema>>;

const SCHEMAS: &str = "#/components/schemas/";

/// An object the document does not describe further. utoipa's `Object` does not say that it may
/// have properties, and clients generated from it drop them.
pub(crate) struct AnyObject;

impl PartialSchema for AnyObject {
    fn schema() -> RefOr<Schema> {
        ObjectBuilder::new()
            .additional_properties(Some(AdditionalProperties::FreeForm(true)))
            .into()
    }
}

impl ToSchema for AnyObject {}

pub(crate) fn complete(document: &mut OpenApi) {
    declare_security_schemes(document);
    name_variants(document);
    drop_unused_schemas(document);
}

fn declare_security_schemes(document: &mut OpenApi) {
    let components = document.components.get_or_insert_default();
    for (name, description) in [
        (
            "bearer",
            "An access token from `/oauth/token` with the scopes the operation lists.",
        ),
        (
            "registration_access_token",
            "The `registration_access_token` the client got when it registered.",
        ),
    ] {
        let scheme = HttpBuilder::new()
            .scheme(HttpAuthScheme::Bearer)
            .description(Some(description));
        components.add_security_scheme(name, SecurityScheme::Http(scheme.build()));
    }
}

/// Gives every variant of a tagged union a schema of its own, with all its fields in it, and the
/// union a `discriminator` that maps to them. Generators make one class of a union without them.
///
/// It leaves alone a union without a tag, and one whose variants would take a name in use.
fn name_variants(document: &mut OpenApi) {
    let Some(components) = &mut document.components else {
        return;
    };
    let schemas = components.schemas.clone();
    for (union, schema) in &schemas {
        let Some(flattened) = union_in(&schemas, schema) else {
            continue;
        };
        let description = match schema {
            RefOr::T(Schema::AllOf(whole)) => whole.description.as_ref(),
            _ => None,
        };
        let Some((tag, values, shapes)) = shapes(&schemas, schema).and_then(tagged) else {
            continue;
        };
        let names: Vec<_> = values
            .iter()
            .map(|value| variant_name(union, value))
            .collect();
        if names
            .iter()
            .any(|name| components.schemas.contains_key(name))
        {
            continue;
        }
        let locations = names.iter().map(|name| format!("{SCHEMAS}{name}"));
        let one_of = names
            .iter()
            .fold(OneOfBuilder::new(), |one_of, name| {
                one_of.item(Ref::from_schema_name(name))
            })
            .description(description.or(flattened.description.as_ref()).cloned())
            .discriminator(Some(Discriminator::with_mapping(
                tag,
                values.into_iter().zip(locations),
            )));
        components.schemas.insert(union.clone(), one_of.into());
        for (name, shape) in names.iter().zip(shapes) {
            components.schemas.insert(name.clone(), shape.into());
        }
    }
}

/// Drops the schemas nothing refers to, such as a union whose fields are now in the variants of
/// another.
fn drop_unused_schemas(document: &mut OpenApi) {
    loop {
        let text = document.to_json().unwrap_or_default();
        let Some(components) = &mut document.components else {
            return;
        };
        let before = components.schemas.len();
        components
            .schemas
            .retain(|name, _| text.contains(&format!("\"{SCHEMAS}{name}\"")));
        if components.schemas.len() == before {
            return;
        }
    }
}

/// `ChangeView` and `matchday.scored` make `MatchdayScoredChange`.
fn variant_name(union: &str, value: &str) -> String {
    value
        .split(['.', '_'])
        .flat_map(|word| {
            let mut letters = word.chars();
            let first = letters.next().map(|letter| letter.to_ascii_uppercase());
            first.into_iter().chain(letters)
        })
        .chain(union.trim_end_matches("View").chars())
        .collect()
}

fn resolve<'a>(schemas: &'a Schemas, schema: &'a RefOr<Schema>) -> Option<&'a Schema> {
    match schema {
        RefOr::T(schema) => Some(schema),
        RefOr::Ref(to) => resolve(
            schemas,
            schemas.get(to.ref_location.strip_prefix(SCHEMAS)?)?,
        ),
    }
}

/// The union `schema` is, or the one flattened into it.
fn union_in<'a>(schemas: &'a Schemas, schema: &'a RefOr<Schema>) -> Option<&'a OneOf> {
    match resolve(schemas, schema)? {
        Schema::OneOf(one_of) => Some(one_of),
        Schema::AllOf(all_of) => all_of.items.iter().find_map(|part| union_in(schemas, part)),
        _ => None,
    }
}

/// Every object `schema` allows, with the fields of all its parts. `None` when it allows more than
/// objects.
fn shapes(schemas: &Schemas, schema: &RefOr<Schema>) -> Option<Vec<Object>> {
    match resolve(schemas, schema)? {
        Schema::Object(object) if object.schema_type == Type::Object.into() => {
            Some(vec![object.clone()])
        }
        Schema::OneOf(one_of) => {
            let variants = one_of.items.iter().map(|variant| shapes(schemas, variant));
            Some(variants.collect::<Option<Vec<_>>>()?.concat())
        }
        Schema::AllOf(all_of) => {
            let mut parts = all_of.items.iter().map(|part| shapes(schemas, part));
            let mut whole = parts.next()??;
            for part in parts {
                let part = part?;
                whole = whole
                    .iter()
                    .flat_map(|one| part.iter().map(|other| merge(one, other)))
                    .collect();
            }
            if let ([only], Some(description)) = (&mut whole[..], &all_of.description) {
                only.description = Some(description.clone());
            }
            Some(whole)
        }
        _ => None,
    }
}

fn merge(one: &Object, other: &Object) -> Object {
    let mut both = one.clone();
    both.properties.extend(other.properties.clone());
    both.required.extend(other.required.clone());
    both.description = both.description.or_else(|| other.description.clone());
    both
}

/// `variants` with the property that tells them apart and what each has for it: they all require
/// it, and each has a value of its own.
fn tagged(variants: Vec<Object>) -> Option<(String, Vec<String>, Vec<Object>)> {
    let (tag, values) = variants.first()?.properties.keys().find_map(|property| {
        let values = variants.iter().map(|variant| constant(variant, property));
        let values: Vec<_> = values.collect::<Option<_>>()?;
        let distinct = values.iter().collect::<BTreeSet<_>>().len() == values.len();
        distinct.then(|| (property.clone(), values))
    })?;
    Some((tag, values, variants))
}

/// The only string a required property of `object` may be.
fn constant(object: &Object, property: &str) -> Option<String> {
    let RefOr::T(Schema::Object(schema)) = object.properties.get(property)? else {
        return None;
    };
    let [value] = schema.enum_values.as_deref()? else {
        return None;
    };
    let required = object.required.iter().any(|name| name == property);
    value.as_str().filter(|_| required).map(str::to_owned)
}
