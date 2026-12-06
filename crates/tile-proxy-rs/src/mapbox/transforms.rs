//! Port of `MapboxStyleTransforms.php`.

use crate::error::{ProxyError, ProxyResult};
use crate::mapbox::layer_merger;
use crate::php;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// `MapboxStyleTransforms::apply()`
pub fn apply(
    mut style: Map<String, Value>,
    style_cfg: &Map<String, Value>,
) -> ProxyResult<Map<String, Value>> {
    let transforms = style_cfg
        .get("transforms")
        .and_then(php::array_values)
        .unwrap_or_default();

    for transform_val in transforms {
        let Some(transform) = transform_val.as_object() else {
            continue;
        };
        let op = transform.get("op").and_then(Value::as_str).unwrap_or("");
        style = match op {
            "removeLayersById" => {
                let ids = transform
                    .get("ids")
                    .and_then(php::array_values)
                    .unwrap_or_default();
                remove_layers_by_id(style, &ids)
            }
            "removeLayersByIdContains" => {
                let contains = transform
                    .get("contains")
                    .map(php::to_string)
                    .unwrap_or_default();
                remove_layers_by_id_contains(style, &contains)
            }
            "setLayerProperties" => set_layer_properties(style, transform)?,
            "mergeAdjacentLayers" => layer_merger::apply(style),
            "mapFonts" => map_fonts(style, transform.get("fonts"))?,
            "removeLayersByIdPrefixExcept" => {
                let prefixes = transform
                    .get("prefixes")
                    .and_then(php::array_values)
                    .unwrap_or_default();
                let except = transform
                    .get("except")
                    .and_then(php::array_values)
                    .unwrap_or_default();
                remove_layers_by_id_prefix_except(style, &prefixes, &except)
            }
            other => {
                return Err(ProxyError::runtime(format!(
                    "Unsupported style transform: \"{other}\""
                )))
            }
        };
    }

    Ok(style)
}

/// `MapboxStyleTransforms::mapFonts()`
pub fn map_fonts(
    mut style: Map<String, Value>,
    fonts_val: Option<&Value>,
) -> ProxyResult<Map<String, Value>> {
    let mut fonts: HashMap<String, String> = HashMap::new();
    match fonts_val {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) if a.is_empty() => {}
        Some(Value::Object(map)) => {
            for (from, to) in map {
                match to.as_str() {
                    Some(t) if !t.is_empty() => {
                        fonts.insert(from.clone(), t.to_string());
                    }
                    _ => return Err(ProxyError::runtime("mapFonts requires a map of font names")),
                }
            }
        }
        _ => return Err(ProxyError::runtime("mapFonts requires a map of font names")),
    }

    fn map_names(value: Value, fonts: &HashMap<String, String>) -> Value {
        match value {
            Value::Array(mut arr) => {
                let op = arr.first().and_then(Value::as_str).map(String::from);
                if matches!(op.as_deref(), Some("get" | "has" | "var")) {
                    return Value::Array(arr);
                }
                if matches!(op.as_deref(), Some("match" | "case")) {
                    let count = arr.len();
                    let mut i = if op.as_deref() == Some("match") { 3 } else { 2 };
                    while i + 1 < count {
                        let item = std::mem::replace(&mut arr[i], Value::Null);
                        arr[i] = map_names(item, fonts);
                        i += 2;
                    }
                    if count > 0 {
                        let last = std::mem::replace(&mut arr[count - 1], Value::Null);
                        arr[count - 1] = map_names(last, fonts);
                    }
                    return Value::Array(arr);
                }
                if arr.iter().all(Value::is_string) {
                    return Value::Array(
                        arr.into_iter()
                            .map(|v| {
                                let s = v.as_str().unwrap_or("");
                                Value::String(
                                    fonts.get(s).cloned().unwrap_or_else(|| s.to_string()),
                                )
                            })
                            .collect(),
                    );
                }
                Value::Array(arr.into_iter().map(|v| map_names(v, fonts)).collect())
            }
            Value::Object(obj) => Value::Object(
                obj.into_iter()
                    .map(|(k, v)| (k, map_names(v, fonts)))
                    .collect(),
            ),
            other => other,
        }
    }

    fn visit(value: Value, fonts: &HashMap<String, String>) -> Value {
        match value {
            Value::Object(obj) => Value::Object(
                obj.into_iter()
                    .map(|(k, child)| {
                        let next = if k == "text-font" {
                            map_names(child, fonts)
                        } else if child.is_object() || child.is_array() {
                            visit(child, fonts)
                        } else {
                            child
                        };
                        (k, next)
                    })
                    .collect(),
            ),
            Value::Array(arr) => Value::Array(
                arr.into_iter()
                    .map(|child| {
                        if child.is_object() || child.is_array() {
                            visit(child, fonts)
                        } else {
                            child
                        }
                    })
                    .collect(),
            ),
            other => other,
        }
    }

    let layers = style
        .remove("layers")
        .unwrap_or_else(|| Value::Array(Vec::new()));
    style.insert("layers".into(), visit(layers, &fonts));
    Ok(style)
}

/// `MapboxStyleTransforms::setLayerProperties()`
pub fn set_layer_properties(
    mut style: Map<String, Value>,
    transform: &Map<String, Value>,
) -> ProxyResult<Map<String, Value>> {
    let empty_map = Map::new();
    let selector = match transform.get("selector") {
        None | Some(Value::Null) => &empty_map,
        Some(Value::Object(m)) => m,
        Some(Value::Array(a)) if a.is_empty() => &empty_map,
        _ => {
            return Err(ProxyError::runtime(
                "setLayerProperties requires selector and properties objects",
            ))
        }
    };
    let properties = match transform.get("properties") {
        None | Some(Value::Null) => &empty_map,
        Some(Value::Object(m)) => m,
        Some(Value::Array(a)) if a.is_empty() => &empty_map,
        _ => {
            return Err(ProxyError::runtime(
                "setLayerProperties requires selector and properties objects",
            ))
        }
    };

    let mut parsed_selector: Vec<(&str, Vec<String>)> = Vec::with_capacity(selector.len());
    for (field, values) in selector {
        if !matches!(
            field.as_str(),
            "ids" | "prefixes" | "sourceLayers" | "types"
        ) {
            return Err(ProxyError::runtime("Invalid setLayerProperties selector"));
        }
        let Some(items) = php::array_values(values) else {
            return Err(ProxyError::runtime("Invalid setLayerProperties selector"));
        };
        let mut strings = Vec::with_capacity(items.len());
        for item in items {
            let Some(s) = item.as_str() else {
                return Err(ProxyError::runtime("Invalid setLayerProperties selector"));
            };
            strings.push(s.to_string());
        }
        parsed_selector.push((field.as_str(), strings));
    }

    for (field, value) in properties {
        if !matches!(
            field.as_str(),
            "paint" | "layout" | "filter" | "minzoom" | "maxzoom"
        ) {
            return Err(ProxyError::runtime("Invalid setLayerProperties property"));
        }
        if matches!(field.as_str(), "paint" | "layout")
            && !matches!(value, Value::Object(_))
            && !matches!(value, Value::Array(a) if a.is_empty())
        {
            return Err(ProxyError::runtime("Invalid setLayerProperties property"));
        }
    }

    let Some(Value::Array(layers)) = style.get_mut("layers") else {
        return Ok(style);
    };

    for layer_val in layers.iter_mut() {
        let Some(layer) = layer_val.as_object_mut() else {
            continue;
        };
        let mut matches_all = true;
        for (field, values) in &parsed_selector {
            let matched = match *field {
                "ids" => layer
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| values.iter().any(|v| v == id))
                    .unwrap_or(false),
                "types" => layer
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|ty| values.iter().any(|v| v == ty))
                    .unwrap_or(false),
                "sourceLayers" => layer
                    .get("source-layer")
                    .and_then(Value::as_str)
                    .map(|sl| values.iter().any(|v| v == sl))
                    .unwrap_or(false),
                "prefixes" => {
                    let id = layer.get("id").map(php::to_string).unwrap_or_default();
                    values.iter().any(|p| id.starts_with(p))
                }
                _ => false,
            };
            if !matched {
                matches_all = false;
                break;
            }
        }
        if !matches_all {
            continue;
        }

        for (field, value) in properties {
            if field == "paint" || field == "layout" {
                let target_map = layer
                    .entry(field.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !target_map.is_object() {
                    *target_map = Value::Object(Map::new());
                }
                if let Some(tmap) = target_map.as_object_mut() {
                    if let Value::Object(props) = value {
                        for (k, prop) in props {
                            if prop.is_null() {
                                tmap.shift_remove(k);
                            } else {
                                tmap.insert(k.clone(), prop.clone());
                            }
                        }
                    }
                }
                if layer
                    .get(field)
                    .and_then(Value::as_object)
                    .map(Map::is_empty)
                    .unwrap_or(false)
                {
                    layer.shift_remove(field);
                }
            } else if value.is_null() {
                layer.shift_remove(field);
            } else {
                layer.insert(field.clone(), value.clone());
            }
        }
    }

    Ok(style)
}

/// `MapboxStyleTransforms::removeLayersById()`
pub fn remove_layers_by_id(mut style: Map<String, Value>, ids: &[&Value]) -> Map<String, Value> {
    let Some(Value::Array(layers)) = style.get_mut("layers") else {
        return style;
    };
    if layers.is_empty() {
        return style;
    }
    let id_set: HashSet<String> = ids
        .iter()
        .filter(|v| v.is_string() || v.is_i64() || v.is_u64())
        .map(|v| php::to_string(v))
        .collect();
    layers.retain(|layer| {
        let Some(obj) = layer.as_object() else {
            return true;
        };
        let Some(id) = obj.get("id") else { return true };
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return true;
        }
        !id_set.contains(&php::to_string(id))
    });
    style
}

/// `MapboxStyleTransforms::removeLayersByIdContains()`
pub fn remove_layers_by_id_contains(
    mut style: Map<String, Value>,
    contains: &str,
) -> Map<String, Value> {
    if contains.is_empty() {
        return style;
    }
    let Some(Value::Array(layers)) = style.get_mut("layers") else {
        return style;
    };
    layers.retain(|layer| {
        let Some(id) = layer
            .as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
        else {
            return true;
        };
        !id.contains(contains)
    });
    style
}

/// `MapboxStyleTransforms::removeLayersByIdPrefixExcept()`
pub fn remove_layers_by_id_prefix_except(
    mut style: Map<String, Value>,
    prefixes: &[&Value],
    except: &[&Value],
) -> Map<String, Value> {
    let prefixes: Vec<&str> = prefixes.iter().filter_map(|v| v.as_str()).collect();
    if prefixes.is_empty() {
        return style;
    }
    let Some(Value::Array(layers)) = style.get_mut("layers") else {
        return style;
    };
    let except_set: HashSet<&str> = except.iter().filter_map(|v| v.as_str()).collect();
    layers.retain(|layer| {
        let Some(id) = layer
            .as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
        else {
            return true;
        };
        for prefix in &prefixes {
            if id.starts_with(prefix) {
                return except_set.contains(id);
            }
        }
        true
    });
    style
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn map_fonts_keeps_expressions_and_other_text_unchanged() {
        let style = json!({
            "layers": [{
                "id": "label",
                "type": "symbol",
                "layout": {
                    "text-font": ["case", ["get", "bold"], ["literal", ["Roboto Medium"]], ["literal", ["Noto Sans Regular", "sans-serif"]]],
                    "text-field": ["format", "Roboto Medium", {"text-font": ["literal", ["Roboto Medium"]]}]
                }
            }]
        })
        .as_object()
        .unwrap()
        .clone();
        let cfg = json!({
            "transforms": [{
                "op": "mapFonts",
                "fonts": {"Roboto Medium": "Ubuntu SemiBold", "Noto Sans Regular": "Ubuntu Regular"}
            }]
        })
        .as_object()
        .unwrap()
        .clone();
        let res = apply(style, &cfg).unwrap();
        assert_eq!(
            res["layers"][0]["layout"]["text-font"],
            json!([
                "case",
                ["get", "bold"],
                ["literal", ["Ubuntu SemiBold"]],
                ["literal", ["Ubuntu Regular", "sans-serif"]]
            ])
        );
        assert_eq!(
            res["layers"][0]["layout"]["text-field"],
            json!(["format", "Roboto Medium", {"text-font": ["literal", ["Ubuntu SemiBold"]]}])
        );
        assert_eq!(res["layers"][0]["id"], json!("label"));
    }

    #[test]
    fn font_mapping_does_not_change_property_names_or_match_labels() {
        let expr = json!([
            "match",
            ["get", "Roboto Medium"],
            ["Roboto Medium", "Noto Sans Regular"],
            ["literal", ["Roboto Medium"]],
            ["get", "Noto Sans Regular"]
        ]);
        let style = json!({"layers": [{"layout": {"text-font": expr.clone()}}]})
            .as_object()
            .unwrap()
            .clone();
        let cfg = json!({"transforms": [{"op": "mapFonts", "fonts": {"Roboto Medium": "Ubuntu SemiBold", "Noto Sans Regular": "Ubuntu Regular"}}]})
            .as_object()
            .unwrap()
            .clone();
        let res = apply(style, &cfg).unwrap();
        let mut expected = expr;
        expected[3] = json!(["literal", ["Ubuntu SemiBold"]]);
        assert_eq!(res["layers"][0]["layout"]["text-font"], expected);
    }

    #[test]
    fn selective_recolour_keeps_filters_and_expressions_intact() {
        let style = json!({
            "layers": [
                {"id": "Building_fill", "type": "fill", "source-layer": "Buildings", "filter": ["==", ["get", "public"], true], "paint": {"fill-color": "#eee", "fill-opacity": 0.8, "fill-pattern": "hatch"}},
                {"id": "Building_outline", "type": "line", "source-layer": "Buildings", "paint": {"line-color": "#111"}},
                {"id": "Park_fill", "type": "fill", "source-layer": "Parks", "paint": {"fill-color": "#afa"}}
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        let expr = json!([
            "interpolate",
            ["linear"],
            ["get", "shade"],
            0,
            "#00415b",
            1,
            "#0083b4"
        ]);
        let cfg = json!({
            "transforms": [{
                "op": "setLayerProperties",
                "selector": {"prefixes": ["Building_"], "sourceLayers": ["Buildings"], "types": ["fill"]},
                "properties": {"paint": {"fill-color": expr.clone(), "fill-pattern": null}, "minzoom": 14}
            }]
        })
        .as_object()
        .unwrap()
        .clone();
        let res = apply(style.clone(), &cfg).unwrap();
        assert_eq!(res["layers"][0]["paint"]["fill-color"], expr);
        assert_eq!(res["layers"][0]["paint"]["fill-opacity"], json!(0.8));
        assert!(res["layers"][0]["paint"].get("fill-pattern").is_none());
        assert_eq!(res["layers"][0]["filter"], style["layers"][0]["filter"]);
        assert_eq!(res["layers"][0]["minzoom"], json!(14));
        assert_eq!(res["layers"][1], style["layers"][1]);
        assert_eq!(res["layers"][2], style["layers"][2]);
    }

    #[test]
    fn transforms_compose_and_null_removes_top_level_and_empty_paint() {
        let style =
            json!({"layers": [{"id": "label", "type": "symbol", "filter": ["has", "name"]}]})
                .as_object()
                .unwrap()
                .clone();
        let cfg = json!({
            "transforms": [
                {"op": "setLayerProperties", "properties": {"layout": {"visibility": "none"}}},
                {"op": "setLayerProperties", "selector": {"ids": ["label"]}, "properties": {"filter": null, "layout": {"text-font": ["Noto Sans Regular"]}}}
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        let res = apply(style, &cfg).unwrap();
        assert!(res["layers"][0].get("filter").is_none());
        assert_eq!(
            res["layers"][0]["layout"],
            json!({"visibility": "none", "text-font": ["Noto Sans Regular"]})
        );

        let pattern_style = json!({"layers": [{"id": "pattern", "type": "fill", "paint": {"fill-pattern": "hatch"}}]})
            .as_object()
            .unwrap()
            .clone();
        let drop_cfg = json!({
            "transforms": [{"op": "setLayerProperties", "selector": {"ids": ["pattern"]}, "properties": {"paint": {"fill-pattern": null}}}]
        })
        .as_object()
        .unwrap()
        .clone();
        let dropped = apply(pattern_style, &drop_cfg).unwrap();
        assert!(dropped["layers"][0].get("paint").is_none());
    }

    #[test]
    fn misspelled_selector_errors() {
        let style = json!({"layers": []}).as_object().unwrap().clone();
        let cfg = json!({
            "transforms": [{"op": "setLayerProperties", "selector": {"sourceLayer": ["Buildings"]}, "properties": {"paint": {"fill-color": "#000"}}}]
        })
        .as_object()
        .unwrap()
        .clone();
        let err = apply(style, &cfg).unwrap_err();
        assert_eq!(err.status(), 500);
        assert!(err
            .to_string()
            .contains("Invalid setLayerProperties selector"));
    }
}
