//! Port of `MapboxStyleLayerMerger.php`.
//!
//! Experimental style-level optimization that merges adjacent compatible `fill`,
//! `line`, or `circle` layers with provably disjoint finite legacy filters into
//! `match` (and lifted camera `interpolate`/`step`) expressions.

use serde_json::{Map, Value};

const DATA_PAINT: &[&str] = &[
    "fill-color",
    "fill-opacity",
    "fill-outline-color",
    "fill-pattern",
    "line-color",
    "line-opacity",
    "line-width",
    "line-gap-width",
    "line-offset",
    "line-blur",
    "line-dasharray",
    "line-pattern",
    "circle-radius",
    "circle-color",
    "circle-blur",
    "circle-opacity",
    "circle-stroke-width",
    "circle-stroke-color",
    "circle-stroke-opacity",
];

/// `MapboxStyleLayerMerger::apply()`
pub fn apply(mut style: Map<String, Value>) -> Map<String, Value> {
    let Some(Value::Array(layers)) = style.get("layers") else {
        return style;
    };

    let referenced: Vec<Value> = layers
        .iter()
        .filter_map(|l| {
            l.as_object()
                .and_then(|o| o.get("ref"))
                .filter(|v| !v.is_null())
                .cloned()
        })
        .collect();

    let mut result: Vec<Value> = Vec::with_capacity(layers.len());
    let mut group: Vec<Value> = Vec::new();
    let mut merged: Option<Value> = None;

    for layer in layers {
        let mut trial = group.clone();
        trial.push(layer.clone());
        let candidate = if trial.len() > 1 {
            merge(&trial, &referenced)
        } else {
            None
        };
        if let Some(cand) = candidate {
            group = trial;
            merged = Some(cand);
        } else {
            if !group.is_empty() {
                result.push(merged.take().unwrap_or_else(|| group[0].clone()));
            }
            group = vec![layer.clone()];
            merged = None;
        }
    }
    if !group.is_empty() {
        result.push(merged.unwrap_or_else(|| group[0].clone()));
    }
    style.insert("layers".into(), Value::Array(result));
    style
}

fn layer_envelope(layer: &Map<String, Value>) -> Map<String, Value> {
    let mut env = layer.clone();
    env.shift_remove("id");
    env.shift_remove("filter");
    env.shift_remove("paint");
    env
}

/// Loose equality matching PHP's `!=` for layer envelopes (unordered object keys,
/// integer/float numeric equivalence).
fn php_loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64()) {
            (Some(ix), Some(iy)) => ix == iy,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(ax), Value::Array(ay)) => {
            ax.len() == ay.len() && ax.iter().zip(ay.iter()).all(|(x, y)| php_loose_eq(x, y))
        }
        (Value::Object(ox), Value::Object(oy)) => {
            ox.len() == oy.len()
                && ox
                    .iter()
                    .all(|(k, vx)| oy.get(k).map(|vy| php_loose_eq(vx, vy)).unwrap_or(false))
        }
        _ => false,
    }
}

/// Exact structural+type equality matching PHP `serialize($a) === serialize($b)`.
fn php_strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            if let (Some(ix), Some(iy)) = (x.as_i64(), y.as_i64()) {
                ix == iy
            } else if x.is_f64() && y.is_f64() {
                x.as_f64() == y.as_f64()
            } else {
                false
            }
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(ax), Value::Array(ay)) => {
            ax.len() == ay.len() && ax.iter().zip(ay.iter()).all(|(x, y)| php_strict_eq(x, y))
        }
        (Value::Object(ox), Value::Object(oy)) => {
            ox.len() == oy.len()
                && ox
                    .iter()
                    .zip(oy.iter())
                    .all(|((kx, vx), (ky, vy))| kx == ky && php_strict_eq(vx, vy))
        }
        _ => false,
    }
}

fn scalar_kind(v: &Value) -> u8 {
    match v {
        Value::String(_) => 1,
        Value::Number(n) if n.is_i64() || n.is_u64() => 2,
        Value::Number(_) => 3,
        Value::Bool(_) => 4,
        _ => 0,
    }
}

fn merge(layers: &[Value], referenced: &[Value]) -> Option<Value> {
    let first = layers.first()?.as_object()?;
    let ty = first.get("type").and_then(Value::as_str)?;
    if !matches!(ty, "fill" | "line" | "circle") {
        return None;
    }

    let first_env = Value::Object(layer_envelope(first));
    let mut paint_keys: Vec<String> = first
        .get("paint")
        .and_then(Value::as_object)
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    paint_keys.sort();

    let mut all_conditions: Vec<Vec<(String, Vec<Value>)>> = Vec::with_capacity(layers.len());
    for layer_val in layers {
        let layer = layer_val.as_object()?;
        let mut keys: Vec<String> = layer
            .get("paint")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        if !php_loose_eq(&Value::Object(layer_envelope(layer)), &first_env) || keys != paint_keys {
            return None;
        }
        if let Some(id) = layer.get("id") {
            if referenced.iter().any(|r| php_strict_eq(r, id)) {
                return None;
            }
        }
        all_conditions.push(conditions(layer.get("filter")));
    }

    // Choose a property with provably disjoint finite sets in every layer.
    let mut chosen_property: Option<String> = None;
    let mut chosen_labels: Vec<Vec<Value>> = Vec::new();
    'outer: for (key, _) in &all_conditions[0] {
        let mut seen: Vec<Value> = Vec::new();
        let mut sets: Vec<Vec<Value>> = Vec::with_capacity(all_conditions.len());
        for cond in &all_conditions {
            let Some((_, values)) = cond.iter().find(|(k, _)| k == key) else {
                continue 'outer;
            };
            if values.is_empty() {
                continue 'outer;
            }
            if values
                .iter()
                .any(|v| seen.iter().any(|s| php_strict_eq(s, v)))
            {
                continue 'outer;
            }
            seen.extend(values.iter().cloned());
            sets.push(values.clone());
        }
        // MapLibre match labels must all have the same scalar type.
        let mut kinds: Vec<u8> = seen.iter().map(scalar_kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        if kinds.len() == 1 {
            chosen_property = Some(key.clone());
            chosen_labels = sets;
            break;
        }
    }

    let property = chosen_property?;
    let mut merged = first.clone();

    for key in &paint_keys {
        let values: Vec<&Value> = layers
            .iter()
            .filter_map(|l| {
                l.as_object()
                    .and_then(|o| o.get("paint"))
                    .and_then(|p| p.get(key))
            })
            .collect();
        if values.len() != layers.len() {
            return None;
        }
        if values.iter().all(|v| php_strict_eq(v, values[0])) {
            continue;
        }
        if !DATA_PAINT.contains(&key.as_str()) {
            return None;
        }
        let expr = paint(&property, &chosen_labels, &values, key)?;
        let paint_obj = merged
            .entry("paint".to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()?;
        paint_obj.insert(key.clone(), expr);
    }

    let filters: Vec<Value> = layers
        .iter()
        .filter_map(|l| l.as_object().and_then(|o| o.get("filter")).cloned())
        .collect();
    if filters.len() != layers.len() {
        return None;
    }
    merged.insert(
        "filter".into(),
        combined_filter(&property, &chosen_labels, &filters),
    );

    let ids: Vec<Value> = layers
        .iter()
        .filter_map(|l| l.as_object().and_then(|o| o.get("id")).cloned())
        .collect();
    let meta = merged
        .entry("metadata".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    if let Some(m) = meta.as_object_mut() {
        m.insert("mapsight:merged-layer-ids".into(), Value::Array(ids));
    }

    Some(Value::Object(merged))
}

/// Necessary finite conditions from legacy `==`/`in` and conjunctions only.
fn conditions(filter: Option<&Value>) -> Vec<(String, Vec<Value>)> {
    let Some(Value::Array(arr)) = filter else {
        return Vec::new();
    };
    if arr.first().and_then(Value::as_str) == Some("all") {
        let mut result: Vec<(String, Vec<Value>)> = Vec::new();
        for child in arr.iter().skip(1) {
            for (prop, vals) in conditions(Some(child)) {
                if let Some((_, existing)) = result.iter_mut().find(|(k, _)| k == &prop) {
                    existing.retain(|v| vals.iter().any(|x| php_strict_eq(v, x)));
                } else {
                    result.push((prop, vals));
                }
            }
        }
        return result;
    }

    let op = arr.first().and_then(Value::as_str);
    let prop = arr.get(1).and_then(Value::as_str);
    let values = if arr.len() > 2 { &arr[2..] } else { &[] };
    let (Some(op), Some(prop)) = (op, prop) else {
        return Vec::new();
    };
    if !matches!(op, "==" | "in") || prop.starts_with('$') || values.is_empty() {
        return Vec::new();
    }
    if op == "==" && values.len() != 1 {
        return Vec::new();
    }
    let all_str_or_int = values
        .iter()
        .all(|v| v.is_string() || v.as_i64().is_some() || v.as_u64().is_some());
    if !all_str_or_int {
        return Vec::new();
    }

    let mut deduped: Vec<Value> = Vec::new();
    for v in values {
        if !deduped.iter().any(|e| php_strict_eq(e, v)) {
            deduped.push(v.clone());
        }
    }
    vec![(prop.to_string(), deduped)]
}

fn combined_filter(property: &str, labels: &[Vec<Value>], filters: &[Value]) -> Value {
    let mut remainders: Vec<Vec<Value>> = Vec::with_capacity(filters.len());
    for filter in filters {
        let clauses: Vec<&Value> = match filter.as_array() {
            Some(a) if a.first().and_then(Value::as_str) == Some("all") => {
                a.iter().skip(1).collect()
            }
            _ => vec![filter],
        };
        let rem: Vec<Value> = clauses
            .into_iter()
            .filter(|clause| {
                let op = clause
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str);
                let prop = clause
                    .as_array()
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_str);
                !(matches!(op, Some("==" | "in")) && prop == Some(property))
            })
            .cloned()
            .collect();
        remainders.push(rem);
    }

    let all_same = remainders.iter().all(|r| {
        r.len() == remainders[0].len()
            && r.iter()
                .zip(remainders[0].iter())
                .all(|(a, b)| php_strict_eq(a, b))
    });

    if all_same {
        let mut membership = vec![Value::String("in".into()), Value::String(property.into())];
        for set in labels {
            membership.extend(set.iter().cloned());
        }
        let membership = Value::Array(membership);
        if remainders[0].is_empty() {
            return membership;
        }
        let mut all = vec![Value::String("all".into()), membership];
        all.extend(remainders[0].iter().cloned());
        return Value::Array(all);
    }

    let mut any = vec![Value::String("any".into())];
    any.extend(filters.iter().cloned());
    Value::Array(any)
}

fn is_camera_function(v: &Value) -> bool {
    v.as_object()
        .map(|o| o.contains_key("stops"))
        .unwrap_or(false)
}

fn paint(property: &str, labels: &[Vec<Value>], values: &[&Value], key: &str) -> Option<Value> {
    let functions: Vec<&Map<String, Value>> = values
        .iter()
        .filter_map(|v| v.as_object().filter(|o| o.contains_key("stops")))
        .collect();
    if functions.is_empty() {
        return match_value(property, labels, values);
    }

    let template = functions[0];
    let allowed_keys = |o: &Map<String, Value>| {
        o.keys()
            .all(|k| matches!(k.as_str(), "stops" | "base" | "type"))
    };
    if !allowed_keys(template) {
        return None;
    }
    let template_type = template
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("exponential");
    if !matches!(template_type, "exponential" | "interval") {
        return None;
    }
    let template_base = template
        .get("base")
        .cloned()
        .unwrap_or_else(|| Value::Number(1.into()));

    let extract_stops = |o: &Map<String, Value>| -> Option<Vec<Value>> {
        let arr = o.get("stops")?.as_array()?;
        let mut zooms = Vec::with_capacity(arr.len());
        for pair in arr {
            let p = pair.as_array()?;
            if p.len() < 2 || !p[0].is_number() {
                return None;
            }
            zooms.push(p[0].clone());
        }
        if zooms.is_empty() {
            None
        } else {
            Some(zooms)
        }
    };

    let stops = extract_stops(template)?;
    for func in &functions {
        if !allowed_keys(func) {
            return None;
        }
        let fstops = extract_stops(func)?;
        if fstops.len() != stops.len()
            || !fstops
                .iter()
                .zip(stops.iter())
                .all(|(a, b)| php_strict_eq(a, b))
        {
            return None;
        }
        let fbase = func
            .get("base")
            .cloned()
            .unwrap_or_else(|| Value::Number(1.into()));
        let ftype = func
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("exponential");
        if !php_strict_eq(&fbase, &template_base) || ftype != template_type {
            return None;
        }
    }

    let step = template.get("type").and_then(Value::as_str) == Some("interval")
        || matches!(key, "line-dasharray" | "line-pattern" | "fill-pattern");

    if stops.len() == 1 {
        let outputs: Vec<&Value> = values
            .iter()
            .map(|v| {
                if is_camera_function(v) {
                    &v["stops"][0][1]
                } else {
                    *v
                }
            })
            .collect();
        return match_value(property, labels, &outputs);
    }

    let mut expr: Vec<Value> = if step {
        vec![
            Value::String("step".into()),
            Value::Array(vec![Value::String("zoom".into())]),
        ]
    } else {
        vec![
            Value::String("interpolate".into()),
            Value::Array(vec![Value::String("exponential".into()), template_base]),
            Value::Array(vec![Value::String("zoom".into())]),
        ]
    };

    for (index, stop) in stops.iter().enumerate() {
        let outputs: Vec<&Value> = values
            .iter()
            .map(|v| {
                if is_camera_function(v) {
                    &v["stops"][index][1]
                } else {
                    *v
                }
            })
            .collect();
        let output = match_value(property, labels, &outputs)?;
        if !step || index > 0 {
            expr.push(stop.clone());
        }
        expr.push(output);
    }

    Some(Value::Array(expr))
}

fn match_value(property: &str, labels: &[Vec<Value>], values: &[&Value]) -> Option<Value> {
    let mut expr = vec![
        Value::String("match".into()),
        Value::Array(vec![
            Value::String("get".into()),
            Value::String(property.into()),
        ]),
    ];

    for (i, value) in values.iter().enumerate() {
        let is_scalar = value.is_boolean() || value.is_number() || value.is_string();
        let is_num_list = value
            .as_array()
            .map(|a| a.iter().all(Value::is_number))
            .unwrap_or(false);
        if (!is_scalar && !is_num_list) || value.as_str().map(|s| s.contains('{')).unwrap_or(false)
        {
            return None;
        }
        let output = if value.is_array() {
            Value::Array(vec![Value::String("literal".into()), (*value).clone()])
        } else {
            (*value).clone()
        };
        if i < values.len() - 1 {
            expr.push(Value::Array(labels[i].clone()));
        }
        expr.push(output);
    }

    Some(Value::Array(expr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapbox::transforms;
    use serde_json::json;

    fn layer(id: &str, filter: Value, color: Value) -> Value {
        json!({
            "id": id,
            "type": "line",
            "source": "tiles",
            "source-layer": "roads",
            "minzoom": 10,
            "maxzoom": 22,
            "layout": {"line-cap": "round"},
            "filter": filter,
            "paint": {"line-color": color, "line-width": 2}
        })
    }

    fn merge_layers(layers: Vec<Value>) -> Vec<Value> {
        let style = json!({"layers": layers}).as_object().unwrap().clone();
        let cfg = json!({"transforms": [{"op": "mergeAdjacentLayers"}]})
            .as_object()
            .unwrap()
            .clone();
        transforms::apply(style, &cfg).unwrap()["layers"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn opt_in_and_shared_filter_factoring() {
        let a = layer(
            "a",
            json!(["all", ["==", "kind", "road"], ["!has", "bridge"]]),
            json!("#fff"),
        );
        let b = layer(
            "b",
            json!(["all", ["in", "kind", "path", "track"], ["!has", "bridge"]]),
            json!("#ccc"),
        );
        let style = json!({"layers": [a.clone(), b.clone()]})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            transforms::apply(style.clone(), &Map::new()).unwrap(),
            style
        );

        let res = merge_layers(vec![a, b]);
        assert_eq!(res.len(), 1);
        assert_eq!(
            res[0]["filter"],
            json!([
                "all",
                ["in", "kind", "road", "path", "track"],
                ["!has", "bridge"]
            ])
        );
        assert_eq!(
            res[0]["paint"]["line-color"],
            json!(["match", ["get", "kind"], ["road"], "#fff", "#ccc"])
        );
        assert_eq!(
            res[0]["metadata"]["mapsight:merged-layer-ids"],
            json!(["a", "b"])
        );
        assert_eq!(res[0]["id"], json!("a"));
    }

    #[test]
    fn different_residual_filters_are_preserved() {
        let a = layer(
            "a",
            json!(["all", ["==", "kind", "road"], ["has", "lanes"]]),
            json!("#fff"),
        );
        let b = layer(
            "b",
            json!(["all", ["==", "kind", "path"], ["!has", "bridge"]]),
            json!("#fff"),
        );
        assert_eq!(
            merge_layers(vec![a.clone(), b.clone()])[0]["filter"],
            json!(["any", a["filter"], b["filter"]])
        );
    }

    #[test]
    fn overlapping_filters_keep_multiple_styles_and_casing_layers() {
        let a = layer(
            "casing",
            json!(["in", "kind", "road", "path"]),
            json!("#fff"),
        );
        let b = layer("fill", json!(["==", "kind", "road"]), json!("#000"));
        assert_eq!(merge_layers(vec![a.clone(), b.clone()]), vec![a, b]);
    }

    #[test]
    fn barriers_and_unsupported_inputs_are_not_merged() {
        let a = layer("a", json!(["==", "kind", "road"]), json!("#fff"));
        let b = layer("b", json!(["==", "kind", "path"]), json!("#fff"));
        for change in [
            json!({"minzoom": 11}),
            json!({"source-layer": "other"}),
            json!({"layout": {"line-cap": "butt"}}),
            json!({"type": "symbol"}),
            json!({"filter": ["==", ["get", "kind"], "path"]}),
            json!({"filter": ["any", ["==", "kind", "path"], ["has", "bridge"]]}),
            json!({"filter": ["==", "kind", null]}),
            json!({"filter": ["==", "kind", 1]}),
        ] {
            let mut other = b.clone();
            for (k, v) in change.as_object().unwrap() {
                other[k] = v.clone();
            }
            assert_eq!(
                merge_layers(vec![a.clone(), other.clone()]),
                vec![a.clone(), other]
            );
        }
        let barrier = json!({"id": "background", "type": "background"});
        assert_eq!(
            merge_layers(vec![a.clone(), barrier.clone(), b.clone()]),
            vec![a.clone(), barrier, b.clone()]
        );
        let r = json!({"id": "ref", "ref": "b"});
        assert_eq!(
            merge_layers(vec![a.clone(), b.clone(), r.clone()]),
            vec![a, b, r]
        );
    }

    #[test]
    fn zoom_functions_are_lifted_above_match() {
        let mut a = layer("a", json!(["==", "kind", "road"]), json!("#fff"));
        let mut b = layer("b", json!(["==", "kind", "path"]), json!("#fff"));
        a["paint"]["line-width"] = json!({"base": 2, "stops": [[10, 1], [16, 10]]});
        b["paint"]["line-width"] = json!({"base": 2, "stops": [[10, 2], [16, 20]]});
        assert_eq!(
            merge_layers(vec![a.clone(), b.clone()])[0]["paint"]["line-width"],
            json!([
                "interpolate",
                ["exponential", 2],
                ["zoom"],
                10,
                ["match", ["get", "kind"], ["road"], 1, 2],
                16,
                ["match", ["get", "kind"], ["road"], 10, 20]
            ])
        );
        b["paint"]["line-width"]["stops"][1][0] = json!(17);
        assert_eq!(merge_layers(vec![a.clone(), b.clone()]), vec![a, b]);
    }

    #[test]
    fn literal_arrays_and_discrete_camera_functions() {
        let mut a = layer("a", json!(["==", "kind", "road"]), json!("#fff"));
        let mut b = layer("b", json!(["==", "kind", "path"]), json!("#fff"));
        a["paint"]["line-dasharray"] = json!({"stops": [[10, [1, 2]], [16, [2, 4]]]});
        b["paint"]["line-dasharray"] = json!([3, 6]);
        let width = merge_layers(vec![a, b])[0]["paint"]["line-dasharray"].clone();
        assert_eq!(
            width,
            json!([
                "step",
                ["zoom"],
                [
                    "match",
                    ["get", "kind"],
                    ["road"],
                    ["literal", [1, 2]],
                    ["literal", [3, 6]]
                ],
                16,
                [
                    "match",
                    ["get", "kind"],
                    ["road"],
                    ["literal", [2, 4]],
                    ["literal", [3, 6]]
                ]
            ])
        );
    }

    #[test]
    fn unsupported_paint_and_existing_expressions_are_untouched() {
        let a = layer("a", json!(["==", "kind", "road"]), json!("#fff"));
        let b = layer("b", json!(["==", "kind", "path"]), json!("#fff"));
        for change in [
            json!({"line-color": ["get", "color"]}),
            json!({"line-translate": [1, 0]}),
            json!({"line-width": {"property": "width", "stops": [[1, 1], [2, 3]]}}),
        ] {
            let mut other = b.clone();
            for (k, v) in change.as_object().unwrap() {
                other["paint"][k] = v.clone();
            }
            assert_eq!(
                merge_layers(vec![a.clone(), other.clone()]),
                vec![a.clone(), other]
            );
        }
    }

    #[test]
    fn single_stop_camera_functions_become_constant_matches() {
        let mut a = layer("a", json!(["==", "kind", "road"]), json!("#fff"));
        let mut b = layer("b", json!(["==", "kind", "path"]), json!("#fff"));
        a["paint"]["line-width"] = json!({"stops": [[10, 2]]});
        b["paint"]["line-width"] = json!({"stops": [[10, 3]]});
        assert_eq!(
            merge_layers(vec![a, b])[0]["paint"]["line-width"],
            json!(["match", ["get", "kind"], ["road"], 2, 3])
        );
    }

    #[test]
    fn numeric_property_names_remain_strings() {
        let a = layer("a", json!(["==", "123", "road"]), json!("#fff"));
        let b = layer("b", json!(["==", "123", "path"]), json!("#000"));
        assert_eq!(
            merge_layers(vec![a, b])[0]["paint"]["line-color"],
            json!(["match", ["get", "123"], ["road"], "#fff", "#000"])
        );
    }
}
