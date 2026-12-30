// SPDX-License-Identifier: EUPL-1.2
//! Geoquery evaluation (CIM 009 4.10) — in-memory, over GeoJSON values,
//! via `geo`'s DE-9IM relate (polygon holes, edge-crossing
//! intersects, line/line, MultiPolygon, topological equals — the planar
//! approximations this file used to carry are retired).
//!
//! The query geometry is parsed ONCE at construction; targets are parsed per
//! evaluation. `near` is metric (local equirectangular projection):
//! `minDistance` measures between the true closest points of the two
//! geometries, `maxDistance` asks for the whole target within the buffer
//! (`within_buffer`); the small
//! equirectangular residual vs PostGIS `ST_DWithin` on geography is the
//! remaining documented ceiling (the SQL path is the metric authority).
//! Known ceiling: per-call relate without a prepared edge index — a
//! PreparedGeometry cache is the matcher lever when 10k subscriptions
//! demand it.

use antares_jsonld::Context;
use antares_model::NgsiError;
use geo::Relate;
use serde_json::Value;
use std::collections::HashMap;

/// The default GeoProperty — the only one backends extract a column for.
pub const LOCATION_IRI: &str = "https://uri.etsi.org/ngsi-ld/location";

/// Vertices one query geometry may carry; above it the parse is refused
/// (BadRequestData), so a relate never runs over an unbounded ring.
pub const MAX_GEO_VERTICES: usize = 1024;

/// `georel` as parsed from the request (4.10), distances in metres.
#[derive(Debug, Clone, PartialEq)]
pub enum Rel {
    /// `near;maxDistance==…` / `near;minDistance==…` — either bound may be absent.
    Near {
        /// `maxDistance` in metres.
        max: Option<f64>,
        /// `minDistance` in metres.
        min: Option<f64>,
    },
    /// `within`
    Within,
    /// `contains`
    Contains,
    /// `intersects`
    Intersects,
    /// `disjoint`
    Disjoint,
    /// `overlaps`
    Overlaps,
    /// `equals`
    Equals,
}

/// The parsed relation of a [`GeoQuery`].
pub type Georel = Rel;

/// A geoquery in the borrowed shape the SQL compilers take (4.10 params
/// as the API already validated them).
#[derive(Clone)]
pub struct GeoSpec<'a> {
    /// The relation.
    pub rel: Rel,
    /// GeoJSON geometry type of the query geometry.
    pub geometry: &'a str,
    /// The query geometry's coordinates.
    pub coordinates: &'a Value,
    /// EXPANDED `geoproperty`; empty means the default (`location`).
    pub geoproperty_iri: &'a str,
}

/// A parsed 4.10 geoquery: the query geometry is parsed once at construction.
#[derive(Debug, Clone, PartialEq)]
pub struct GeoQuery {
    /// The relation.
    pub rel: Georel,
    /// GeoJSON geometry type of the query geometry.
    pub geometry: String,
    /// The query geometry's coordinates.
    pub coordinates: Value,
    /// The `geoproperty` term as sent (empty = default `location`).
    pub geoproperty: String,
    /// Parsed once at construction.
    query_geom: geo_types::Geometry<f64>,
}

/// Coordinate positions in a GeoJSON `coordinates` value — the leaves of its
/// nested arrays, at whatever depth the geometry type nests them.
fn count_positions(v: &Value) -> usize {
    match v.as_array() {
        Some(a) if a.first().is_some_and(Value::is_array) => a.iter().map(count_positions).sum(),
        Some(_) => 1,
        None => 0,
    }
}

/// Every position of a geometry a REQUEST carries in is an edge walked once
/// per candidate entity (`relate`, `min_distance_m`), so the count is bounded
/// by `bounds::MAX_GEO_VERTICES` before the geometry is built. Geometries
/// already stored as entity attributes are not capped — they are the targets,
/// evaluated once each.
fn check_vertex_budget(coords: &Value) -> Result<(), String> {
    let n = count_positions(coords);
    if n > MAX_GEO_VERTICES {
        return Err(format!(
            "geometry has {n} coordinate positions (maximum {})",
            MAX_GEO_VERTICES
        ));
    }
    Ok(())
}

/// 4.23: reference geometry for distance ordering (orderFrom/orderGeometry),
/// also the 4.7 well-formedness check for a registration's geometries.
pub fn parse_ref_geometry(gtype: &str, coords: &Value) -> Result<geo_types::Geometry<f64>, String> {
    check_vertex_budget(coords)?;
    parse_geometry(gtype, coords)
}

/// 4.23: metres from the reference geometry to a target GeoJSON value —
/// the same metric minimum distance as `near` (4.10). None when the target
/// is not a valid geometry.
pub fn order_distance_m(refg: &geo_types::Geometry<f64>, target: &Value) -> Option<f64> {
    let (t, c) = (
        target.get("type").and_then(Value::as_str)?,
        target.get("coordinates")?,
    );
    let target = parse_geometry(t, c).ok()?;
    Some(min_distance_m(refg, &target))
}

/// metres per degree of latitude (WGS-84 mean)
const DEG_M: f64 = 111_319.490_793;

/// 4.10 near / 4.23 ordering: minimum distance in metres between two
/// geometries. Both are projected into a local equirectangular plane
/// (x = lon·cos(lat₀)), so closest-point selection is metric and EXTENDED
/// reference and target geometries both measure from their true closest
/// points; intersecting/containing pairs are distance 0.
/// Known ceiling: equirectangular residual (<~0.5 % over sub-1000 km spans, no
/// antimeridian wrap) — the PostGIS geography path stays the metric
/// authority; geodesic segment distance if a geo TP ever demands exactness.
fn min_distance_m(a: &geo_types::Geometry<f64>, b: &geo_types::Geometry<f64>) -> f64 {
    use geo::algorithm::line_measures::{Distance, Euclidean};
    match in_metres(a, b) {
        Some((a, b)) => Euclidean.distance(&a, &b),
        // A geometry with no position has no bounding box. RFC 7946 3.1:
        // "GeoJSON processors MAY interpret Geometry objects with empty
        // `coordinates` arrays as null objects" — nothing is near a null
        // object, and reading the absent box as the origin made an empty
        // stored geometry match every `near` query in the tenant.
        None => f64::INFINITY,
    }
}

/// Both geometries in metres on the shared local equirectangular projection;
/// `None` when one of them has no position.
fn in_metres(
    a: &geo_types::Geometry<f64>,
    b: &geo_types::Geometry<f64>,
) -> Option<(geo_types::Geometry<f64>, geo_types::Geometry<f64>)> {
    use geo::algorithm::{BoundingRect, MapCoords};
    let mid_lat =
        |g: &geo_types::Geometry<f64>| g.bounding_rect().map(|r| (r.min().y + r.max().y) / 2.0);
    let lat0 = (mid_lat(a)? + mid_lat(b)?) / 2.0;
    let k = lat0.to_radians().cos().max(1e-9);
    let proj = |g: &geo_types::Geometry<f64>| {
        g.map_coords(|c| geo_types::Coord {
            x: c.x * k * DEG_M,
            y: c.y * DEG_M,
        })
    };
    Some((proj(a), proj(b)))
}

/// 4.10 maxDistance: the whole target lies within the buffer of `m` metres
/// round the reference, its edge included. A target only partly inside is
/// not within it.
fn within_buffer(
    reference: &geo_types::Geometry<f64>,
    target: &geo_types::Geometry<f64>,
    m: f64,
) -> bool {
    use geo::algorithm::line_measures::{Distance, Euclidean};
    use geo::algorithm::{Buffer, CoordsIter};
    use geo_types::Geometry::{MultiPoint, Point};
    let Some((r, t)) = in_metres(reference, target) else {
        return false;
    };
    let vertices_in = t
        .coords_iter()
        .all(|c| Euclidean.distance(&Point(c.into()), &r) <= m);
    // The distance to a single point grows outwards, so a shape whose vertices
    // are in range is in range as a whole. Round any other reference an edge or
    // the inside of the target can leave the buffer between them.
    vertices_in
        && (matches!(t, Point(_) | MultiPoint(_))
            || matches!(r, Point(_))
            || t.relate(&r.buffer(m)).is_coveredby())
}

/// GeoJSON `{type, coordinates}` → geo_types. 4.7.2 admits a geometry only
/// when it meets "the syntax and restrictions mandated by IETF RFC 7946 \[8\]
/// when representing a valid Geometry of the type specified", so the shape
/// and the WGS84 coordinate range are checked by the one validator the write
/// path uses: a reference geometry the broker would not have stored is a 400,
/// and a target that is not a geometry is a non-match.
fn parse_geometry(gtype: &str, coords: &Value) -> Result<geo_types::Geometry<f64>, String> {
    antares_jsonld::expand::check_geometry(gtype, coords)?;
    let gj = serde_json::json!({"type": gtype, "coordinates": coords});
    let geom: geojson::Geometry =
        serde_json::from_value(gj).map_err(|e| format!("invalid GeoJSON geometry: {e}"))?;
    geo_types::Geometry::<f64>::try_from(geom).map_err(|e| format!("invalid geometry: {e}"))
}

impl GeoQuery {
    /// Build from query params; `None` when no georel present. Validates per
    /// 4.10 (georel present ⇒ geometry+coordinates required and well-formed).
    /// The 4.11 twin is `antares_api::temporal::TemporalQ::from_params`: the
    /// name is the workspace convention for one query family parsed from its
    /// own parameters, and the two share no code.
    pub fn from_params(params: &HashMap<String, String>) -> Result<Option<Self>, NgsiError> {
        let Some(georel) = params.get("georel") else {
            if params.contains_key("geometry") || params.contains_key("coordinates") {
                return Err(NgsiError::BadRequestData(
                    "geometry/coordinates given without georel".into(),
                ));
            }
            return Ok(None);
        };
        let bad = NgsiError::BadRequestData;
        let mut parts = georel.split(';');
        let base = parts.next().unwrap_or("").trim();
        let mut max = None;
        let mut min = None;
        // 4.10 PositiveNumber: RFC 8259 Number "excluding the 'minus' symbol
        // and excluding the number 0".
        let positive = |v: &str, name: &str| -> Result<f64, NgsiError> {
            // the RFC 8259 grammar first: a float parse also takes `+5`,
            // `.5` and `5.`, none of which is a JSON Number
            if !crate::is_json_number(v) {
                return Err(bad(format!("invalid {name} {v:?}")));
            }
            let n = v
                .parse::<f64>()
                .map_err(|_| bad(format!("invalid {name} {v:?}")))?;
            // NaN and the infinities parse as valid f64 but are not RFC 8259
            // Numbers; the Greater-only comparison rejects NaN as well.
            if !n.is_finite() || n.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                return Err(bad(format!("{name} must be a positive non-zero number")));
            }
            Ok(n)
        };
        for p in parts {
            let p = p.trim();
            // 4.10 nearRel = nearOp andOp distance equal PositiveNumber —
            // exactly one distance modifier is in the grammar.
            if max.is_some() || min.is_some() {
                return Err(bad("near takes a single distance modifier".into()));
            }
            if let Some(v) = p.strip_prefix("maxDistance==") {
                max = Some(positive(v, "maxDistance")?);
            } else if let Some(v) = p.strip_prefix("minDistance==") {
                min = Some(positive(v, "minDistance")?);
            } else {
                return Err(bad(format!("invalid georel modifier {p:?}")));
            }
        }
        if base != "near" && (max.is_some() || min.is_some()) {
            return Err(bad(format!("georel {base} takes no distance (4.10)")));
        }
        let rel = match base {
            "near" => {
                if max.is_none() && min.is_none() {
                    return Err(bad("near requires maxDistance or minDistance".into()));
                }
                Georel::Near { max, min }
            }
            "within" => Georel::Within,
            "contains" => Georel::Contains,
            "intersects" => Georel::Intersects,
            "equals" => Georel::Equals,
            "disjoint" => Georel::Disjoint,
            "overlaps" => Georel::Overlaps,
            other => return Err(bad(format!("invalid georel {other:?}"))),
        };
        let geometry = params
            .get("geometry")
            .ok_or_else(|| bad("georel requires geometry".into()))?
            .clone();
        const GEOMETRIES: &[&str] = &[
            "Point",
            "MultiPoint",
            "LineString",
            "MultiLineString",
            "Polygon",
            "MultiPolygon",
        ];
        if !GEOMETRIES.contains(&geometry.as_str()) {
            return Err(bad(format!("invalid geometry {geometry:?}")));
        }
        let coords_raw = params
            .get("coordinates")
            .ok_or_else(|| bad("georel requires coordinates".into()))?;
        let coordinates: Value = serde_json::from_str(coords_raw)
            .map_err(|_| bad(format!("invalid coordinates {coords_raw:?}")))?;
        if !coordinates.is_array() {
            return Err(bad("coordinates must be a JSON array".into()));
        }
        check_vertex_budget(&coordinates).map_err(bad)?;
        let query_geom = parse_geometry(&geometry, &coordinates).map_err(bad)?;
        Ok(Some(Self {
            rel,
            geometry,
            coordinates,
            geoproperty: params.get("geoproperty").cloned().unwrap_or_default(),
            query_geom,
        }))
    }

    /// The entity against the query: every instance of the target GeoProperty
    /// (the default `location`, or the expanded `geoproperty`) is a candidate.
    pub fn matches(&self, doc: &Value, ctx: &Context) -> bool {
        let iri = if self.geoproperty.is_empty() {
            LOCATION_IRI.to_owned()
        } else {
            ctx.expand_key(&self.geoproperty)
        };
        let Some(instances) = doc.get(&iri).and_then(Value::as_array) else {
            return false;
        };
        instances.iter().any(|inst| {
            inst.get("value")
                .is_some_and(|geo| self.matches_geometry(geo))
        })
    }

    /// The same query, in the shape `antares-sql` compiles to PostGIS.
    /// `geoproperty` is expanded here because the compiler only pushes down
    /// the DEFAULT GeoProperty — the one with an extracted column.
    pub fn to_sql_spec<'a>(&'a self, ctx: &antares_jsonld::Context) -> Option<GeoSpec<'a>> {
        let (spec, iri) = self.to_instance_spec(ctx);
        (iri == LOCATION_IRI).then_some(spec)
    }

    /// 5.7.4.4 S3: the prefilter shape for the temporal store — like
    /// `to_sql_spec` but for the per-instance `attr_instances.geo_value`
    /// rows, where EVERY geoproperty has extracted geometries; returns the
    /// spec plus the expanded IRI the windowed EXISTS binds as `attr_id`.
    pub fn to_instance_spec<'a>(&'a self, ctx: &antares_jsonld::Context) -> (GeoSpec<'a>, String) {
        let rel = self.rel.clone();
        let iri = if self.geoproperty.is_empty() {
            LOCATION_IRI.to_owned()
        } else {
            ctx.expand_key(&self.geoproperty)
        };
        (
            GeoSpec {
                rel,
                geometry: &self.geometry,
                coordinates: &self.coordinates,
                geoproperty_iri: "",
            },
            iri,
        )
    }

    /// One target GeoJSON value against the query. A malformed TARGET is a
    /// non-match (queries 400 at parse; stored data must never 500 a read).
    pub fn matches_geometry(&self, geo: &Value) -> bool {
        let (Some(t), Some(c)) = (
            geo.get("type").and_then(Value::as_str),
            geo.get("coordinates"),
        ) else {
            return false;
        };
        let Ok(target) = parse_geometry(t, c) else {
            return false;
        };
        let q = &self.query_geom;
        match &self.rel {
            Georel::Near { max, min } => {
                // 4.10: maxDistance = WITHIN the (closed) buffer;
                // minDistance = DISJOINT with the buffer — boundary contact
                // is not disjoint => strictly d > min.
                max.is_none_or(|m| within_buffer(q, &target, m))
                    && min.is_none_or(|m| min_distance_m(q, &target) > m)
            }
            Georel::Equals => {
                // literal-identical geometry is equal even when the ring is
                // technically invalid (self-intersecting fixtures exist in
                // the wild — DE-9IM is undefined there); topo-equal covers
                // reordered-but-equivalent rings.
                (t == self.geometry && *c == self.coordinates) || target.relate(q).is_equal_topo()
            }
            Georel::Within => target.relate(q).is_within(),
            Georel::Contains => target.relate(q).is_contains(),
            Georel::Intersects => target.relate(q).is_intersects(),
            Georel::Disjoint => !target.relate(q).is_intersects(),
            Georel::Overlaps => target.relate(q).is_overlaps(),
        }
    }

    /// The query against the area a Context Source Registration covers. TS
    /// 104 175 12.3.3.4: it matches "if the location directly matches or if
    /// the location possibly contains locations that would match the
    /// geoquery". Contact with the edge counts as possible: one source asked
    /// for nothing costs less than one left out.
    pub fn may_match_in(&self, area: &Value) -> bool {
        if self.matches_geometry(area) {
            return true;
        }
        let (Some(t), Some(c)) = (
            area.get("type").and_then(Value::as_str),
            area.get("coordinates"),
        ) else {
            return false;
        };
        let Ok(area) = parse_geometry(t, c) else {
            return false;
        };
        // a Point contains no location but itself
        if matches!(area, geo_types::Geometry::Point(_)) {
            return false;
        }
        let q = &self.query_geom;
        match &self.rel {
            Georel::Near { max, min } => {
                max.is_none_or(|m| min_distance_m(q, &area) <= m)
                    && min.is_none_or(|m| {
                        in_metres(q, &area).is_some() && !within_buffer(q, &area, m)
                    })
            }
            Georel::Equals | Georel::Contains => q.relate(&area).is_coveredby(),
            Georel::Within | Georel::Intersects | Georel::Overlaps => {
                area.relate(q).is_intersects()
            }
            Georel::Disjoint => !area.relate(q).is_coveredby(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(rel: &str, gtype: &str, coords: &str) -> GeoQuery {
        let mut params = HashMap::new();
        params.insert("georel".to_owned(), rel.to_owned());
        params.insert("geometry".to_owned(), gtype.to_owned());
        params.insert("coordinates".to_owned(), coords.to_owned());
        GeoQuery::from_params(&params).unwrap().unwrap()
    }

    fn geoval(gtype: &str, coords: Value) -> Value {
        json!({"type": gtype, "coordinates": coords})
    }

    /// 4.10 minDistance: farther than the minimum matches, nearer does not.
    #[test]
    fn min_distance_keeps_only_the_farther_side() {
        let g = q("near;minDistance==1000", "Point", "[10,60]");
        assert!(g.matches_geometry(&geoval("Point", json!([10.0, 61.0]))));
        assert!(!g.matches_geometry(&geoval("Point", json!([10.0, 60.001]))));
    }

    /// TS 104 175 12.3.3.4: a registration matches when its area may hold a
    /// location that matches, for each relationship; an area that cannot
    /// does not.
    #[test]
    fn a_registered_area_matches_when_it_may_hold_a_matching_location() {
        let square =
            |x: f64, d: f64| json!([[[x, 0.0], [x + d, 0.0], [x + d, d], [x, d], [x, 0.0]]]);
        let area = geoval("Polygon", square(0.0, 10.0));
        let far = geoval("Polygon", square(50.0, 10.0));
        let city = square(4.0, 1.0).to_string();
        for (rel, gtype, coords) in [
            ("near;maxDistance==5000", "Point", "[5,5]"),
            ("within", "Polygon", city.as_str()),
            ("intersects", "Polygon", city.as_str()),
            ("overlaps", "Polygon", city.as_str()),
            ("contains", "Point", "[5,5]"),
            ("equals", "Point", "[5,5]"),
        ] {
            let g = q(rel, gtype, coords);
            assert!(g.may_match_in(&area), "{rel}");
            assert!(!g.may_match_in(&far), "{rel} far away");
        }
        // part of the area is farther than the minimum, or outside the polygon
        let world = "[[[-1,-1],[20,-1],[20,20],[-1,20],[-1,-1]]]";
        for (some, none) in [
            (
                q("near;minDistance==5000", "Point", "[5,5]"),
                q("near;minDistance==5000000", "Point", "[5,5]"),
            ),
            (
                q("disjoint", "Polygon", &city),
                q("disjoint", "Polygon", world),
            ),
        ] {
            assert!(some.may_match_in(&area), "{:?}", some.rel);
            assert!(
                !none.may_match_in(&geoval("Polygon", square(2.0, 3.0))),
                "{:?}",
                none.rel
            );
        }
        // a Point is matched as itself
        let edge = geoval("Point", json!([4.0, 0.5]));
        assert!(!q("within", "Polygon", &city).may_match_in(&edge));
        assert!(!q("near;maxDistance==5000", "Point", "[5,5]")
            .may_match_in(&json!({"type": "Polygon"})));
    }

    /// A self-intersecting (bow-tie) query ring is evaluated, not refused: ETSI `019_11_06`
    /// queries `within` such a polygon and expects its match. Every area relation answers
    /// without a panic, and a point inside one lobe is `within` it.
    #[test]
    fn an_area_relation_evaluates_a_self_intersecting_ring() {
        let ring = "[[[0,0],[2,2],[2,0],[0,2],[0,0]]]";
        let inside = geoval("Point", json!([1.8, 1.0]));
        for rel in [
            "contains",
            "intersects",
            "overlaps",
            "disjoint",
            "near;maxDistance==10",
        ] {
            let _ = q(rel, "Polygon", ring).matches_geometry(&inside);
        }
        assert!(q("within", "Polygon", ring).matches_geometry(&inside));
    }

    /// equals: a literally identical geometry is equal even where DE-9IM is
    /// undefined, as for a self-intersecting (bow-tie) ring.
    #[test]
    fn equals_holds_for_a_literally_identical_invalid_ring() {
        let ring = "[[[0,0],[2,2],[2,0],[0,2],[0,0]]]";
        let g = q("equals", "Polygon", ring);
        let same: Value = serde_json::from_str(ring).expect("ring");
        assert!(g.matches_geometry(&geoval("Polygon", same)));
    }

    /// 4.10 near with an EXTENDED reference geometry: "near;maxDistance==x
    /// (in meters)" is the distance to the reference GEOMETRY — measured
    /// from its closest point, not from its first coordinate.
    #[test]
    fn clause_4_10_near_extended_reference() {
        // LineString [0,60]→[10,60]; the target sits ~1 km north of the
        // EAST end (~557 km from the first coordinate)
        let g = q("near;maxDistance==2000", "LineString", "[[0,60],[10,60]]");
        assert!(
            g.matches_geometry(&geoval("Point", json!([10.0, 60.009]))),
            "distance must be measured from the closest point of the line"
        );
        // ~111 km north of the line must NOT match
        assert!(!g.matches_geometry(&geoval("Point", json!([10.0, 61.0]))));
    }

    /// 4.10 near: closest-point selection on an extended TARGET is METRIC —
    /// at lat 85 a 1°-longitude offset (~9.7 km) is closer than a
    /// 0.6°-latitude offset (~67 km), though planar lon/lat says otherwise.
    #[test]
    fn clause_4_10_near_metric_closest_point_high_latitude() {
        let target = geoval("LineString", json!([[0.0, 85.6], [1.0, 85.0]]));
        assert!(q("near;minDistance==5000", "Point", "[0,85]").matches_geometry(&target));
        assert!(
            !q("near;minDistance==20000", "Point", "[0,85]").matches_geometry(&target),
            "metric closest point is the lon-offset end (~9.7 km)"
        );
    }

    /// 4.10 maxDistance: "it has to be within the buffer geometric object" —
    /// the whole target, not its closest point (ETSI 019_48_16, 019_48_17).
    #[test]
    fn clause_4_10_max_distance_holds_for_the_whole_target() {
        // the equator end is ~1.1 km away, the far end ~11 km
        let line = geoval("LineString", json!([[0.01, 0.0], [0.1, 0.0]]));
        assert!(!q("near;maxDistance==2000", "Point", "[0,0]").matches_geometry(&line));
        assert!(q("near;maxDistance==12000", "Point", "[0,0]").matches_geometry(&line));
        // round a polygon the reference is inside of
        let ring = json!([[
            [-0.1, -0.1],
            [0.1, -0.1],
            [0.1, 0.1],
            [-0.1, 0.1],
            [-0.1, -0.1]
        ]]);
        let square = geoval("Polygon", ring);
        assert!(!q("near;maxDistance==12000", "Point", "[0,0]").matches_geometry(&square));
        assert!(q("near;maxDistance==16000", "Point", "[0,0]").matches_geometry(&square));
        // each end is near one of the points, the middle is ~5.5 km from both
        let between = geoval("LineString", json!([[0.0, 0.0], [0.1, 0.0]]));
        let ends = "[[0,0],[0.1,0]]";
        assert!(!q("near;maxDistance==2000", "MultiPoint", ends).matches_geometry(&between));
        assert!(q("near;maxDistance==6000", "MultiPoint", ends).matches_geometry(&between));
        assert!(q("near;maxDistance==1", "LineString", ends).matches_geometry(&between));
        // the ring is on the reference line, the inside is not
        let outline = "[[-0.1,-0.1],[0.1,-0.1],[0.1,0.1],[-0.1,0.1],[-0.1,-0.1]]";
        assert!(!q("near;maxDistance==2000", "LineString", outline).matches_geometry(&square));
        // an empty geometry is near nothing
        assert!(!q("near;maxDistance==2000", "Point", "[0,0]")
            .matches_geometry(&geoval("MultiPoint", json!([]))));
    }

    #[test]
    fn near_point() {
        let g = q("near;maxDistance==2000", "Point", "[2.29,48.85]");
        let ctx = crate::test_core();
        let doc = json!({
            "https://uri.etsi.org/ngsi-ld/location": [
                {"type": "GeoProperty", "value": {"type": "Point", "coordinates": [2.30, 48.86]}}
            ]
        });
        assert!(g.matches(&doc, &ctx));
        let far = json!({
            "https://uri.etsi.org/ngsi-ld/location": [
                {"type": "GeoProperty", "value": {"type": "Point", "coordinates": [10.0, 50.0]}}
            ]
        });
        assert!(!g.matches(&far, &ctx));
    }

    #[test]
    fn within_polygon_and_holes() {
        // A polygon HOLE excludes points — the planar approximation
        // this replaces got this wrong by only reading outer rings.
        let g = q(
            "within",
            "Polygon",
            "[[[0,0],[10,0],[10,10],[0,10],[0,0]],[[4,4],[6,4],[6,6],[4,6],[4,4]]]",
        );
        assert!(g.matches_geometry(&geoval("Point", json!([2, 2]))));
        assert!(
            !g.matches_geometry(&geoval("Point", json!([5, 5]))),
            "point in the hole is NOT within"
        );
    }

    #[test]
    fn edge_crossing_intersects_and_line_line() {
        // two lines crossing mid-edge share no vertex — the old
        // shared-point approximation missed this
        let g = q("intersects", "LineString", "[[0,0],[10,10]]");
        assert!(g.matches_geometry(&geoval("LineString", json!([[0, 10], [10, 0]]))));
        assert!(!g.matches_geometry(&geoval("LineString", json!([[20, 20], [30, 30]]))));
        // polygon edge crossing without contained vertices
        let g = q("intersects", "Polygon", "[[[0,0],[4,0],[4,4],[0,4],[0,0]]]");
        assert!(g.matches_geometry(&geoval(
            "Polygon",
            json!([[[-1, 1], [5, 1], [5, 3], [-1, 3], [-1, 1]]])
        )));
    }

    #[test]
    fn multipolygon_and_topological_equals() {
        let g = q(
            "within",
            "MultiPolygon",
            "[[[[0,0],[4,0],[4,4],[0,4],[0,0]]],[[[10,10],[14,10],[14,14],[10,14],[10,10]]]]",
        );
        assert!(g.matches_geometry(&geoval("Point", json!([12, 12]))));
        assert!(!g.matches_geometry(&geoval("Point", json!([7, 7]))));
        // equals is topological, not literal-coordinate order
        let g = q("equals", "Polygon", "[[[0,0],[4,0],[4,4],[0,4],[0,0]]]");
        assert!(g.matches_geometry(&geoval(
            "Polygon",
            json!([[[4, 0], [4, 4], [0, 4], [0, 0], [4, 0]]])
        )));
    }

    #[test]
    fn malformed_rings_are_400_on_query_and_nonmatch_on_target() {
        let mut params = HashMap::new();
        params.insert("georel".to_owned(), "within".to_owned());
        params.insert("geometry".to_owned(), "Polygon".to_owned());
        params.insert("coordinates".to_owned(), "[[[0,0],[4,0],[4,4]]]".to_owned());
        assert!(
            GeoQuery::from_params(&params).is_err(),
            "3-position ring must 400"
        );
        params.insert(
            "coordinates".to_owned(),
            "[[[0,0],[4,0],[4,4],[0,4]]]".to_owned(),
        );
        assert!(
            GeoQuery::from_params(&params).is_err(),
            "unclosed ring must 400"
        );
        // stored (target) data malformed: non-match, never an error
        let g = q("within", "Polygon", "[[[0,0],[4,0],[4,4],[0,4],[0,0]]]");
        assert!(!g.matches_geometry(&geoval("Polygon", json!([[[0, 0], [4, 0]]]))));
    }

    #[test]
    fn rejects_bad_params() {
        let mut params = HashMap::new();
        params.insert("georel".to_owned(), "nearish".to_owned());
        assert!(GeoQuery::from_params(&params).is_err());
    }

    /// 4.10 leaves the size of the reference geometry open, and a POST query
    /// carries its coordinates in the body, not the URI. Every position is an
    /// edge `relate` walks once per candidate entity, so an over-cap geometry
    /// is BadRequestData and NO entity is evaluated.
    #[test]
    #[cfg_attr(miri, ignore)] // a cap-sized input: past the weekly Miri job's 90 min
    fn oversized_query_geometry_is_rejected_before_any_entity_is_scanned() {
        let cap = MAX_GEO_VERTICES;
        // a closed ring of n positions on the unit circle
        let ring = |n: usize| {
            let pts: Vec<String> = (0..n - 1)
                .map(|i| {
                    let a = std::f64::consts::TAU * i as f64 / (n - 1) as f64;
                    format!("[{},{}]", a.cos(), a.sin())
                })
                .collect();
            format!("[[{},{}]]", pts.join(","), pts[0])
        };
        let ctx = crate::test_core();
        let corpus: Vec<Value> = (0..8)
            .map(|i| {
                json!({"https://uri.etsi.org/ngsi-ld/location": [
                    {"type": "GeoProperty",
                     "value": {"type": "Point", "coordinates": [i as f64 / 1e3, 0.0]}}
                ]})
            })
            .collect();
        // counts the entities the query actually touches — it can only run
        // once a geometry was accepted
        let scanned = std::cell::Cell::new(0usize);
        let scan = |params: &HashMap<String, String>| -> Result<(), NgsiError> {
            let g = GeoQuery::from_params(params)?.expect("georel present");
            for doc in &corpus {
                scanned.set(scanned.get() + 1);
                let _ = g.matches(doc, &ctx);
            }
            Ok(())
        };
        let mut params = HashMap::new();
        params.insert("georel".to_owned(), "within".to_owned());
        params.insert("geometry".to_owned(), "Polygon".to_owned());
        params.insert("coordinates".to_owned(), ring(cap + 1));
        assert!(
            matches!(scan(&params), Err(NgsiError::BadRequestData(_))),
            "over the cap must be rejected as BadRequestData"
        );
        assert_eq!(
            scanned.get(),
            0,
            "the rejection lands before any entity is evaluated"
        );
        // …and the ceiling itself still parses — which also proves the
        // counter above is not vacuous
        params.insert("coordinates".to_owned(), ring(cap));
        assert!(scan(&params).is_ok(), "exactly at the cap is accepted");
        assert_eq!(scanned.get(), corpus.len());
        // a MultiPoint spends the same budget across its members
        params.insert("georel".to_owned(), "intersects".to_owned());
        params.insert("geometry".to_owned(), "MultiPoint".to_owned());
        let pts: Vec<String> = (0..=cap)
            .map(|i| format!("[{},0]", i as f64 / 1e6))
            .collect();
        params.insert("coordinates".to_owned(), format!("[{}]", pts.join(",")));
        assert!(
            GeoQuery::from_params(&params).is_err(),
            "the cap counts leaves, not rings"
        );
    }

    /// A MultiPolygon nests its positions three levels down, so a length
    /// check on the top-level array sees a couple of hundred members and
    /// passes while the geometry spends more than the whole budget. The cap
    /// counts leaves, at whatever depth the geometry type puts them.
    #[test]
    fn nested_multipolygon_cannot_smuggle_vertices_past_the_cap() {
        let cap = MAX_GEO_VERTICES;
        // the squares march along a meridian band, so 205 of them still sit
        // inside the WGS84 longitude range a reference geometry must respect
        let square = |i: usize| {
            let x = i as f64 * 0.7 - 100.0;
            json!([[[x, 0.0], [x + 0.5, 0.0], [x + 0.5, 0.5], [x, 0.5], [x, 0.0]]])
        };
        let members = cap / 5 + 1; // 5 positions per member => one over the cap
        let coords: Vec<Value> = (0..members).map(square).collect();
        assert!(
            members <= cap,
            "a top-level length check would see {members} members and pass"
        );
        let mut params = HashMap::new();
        params.insert("georel".to_owned(), "intersects".to_owned());
        params.insert("geometry".to_owned(), "MultiPolygon".to_owned());
        params.insert("coordinates".to_owned(), json!(coords).to_string());
        assert!(
            matches!(
                GeoQuery::from_params(&params),
                Err(NgsiError::BadRequestData(_))
            ),
            "nested positions count against the same budget"
        );
        // one member fewer is inside the budget and still parses
        params.insert(
            "coordinates".to_owned(),
            json!(coords[..members - 1]).to_string(),
        );
        assert!(GeoQuery::from_params(&params).is_ok());
    }

    /// 4.23 ordering: the reference geometry is measured against every result
    /// row, so it carries the same vertex ceiling as a geoquery geometry.
    #[test]
    fn ordering_reference_geometry_carries_the_same_vertex_cap() {
        let n = MAX_GEO_VERTICES + 1;
        let pts: Vec<Value> = (0..n).map(|i| json!([i as f64 / 1e6, 0.0])).collect();
        assert!(
            parse_ref_geometry("MultiPoint", &json!(pts)).is_err(),
            "an oversized ordering reference must be rejected"
        );
        assert!(parse_ref_geometry("Point", &json!([1.0, 2.0])).is_ok());
    }

    /// 4.10: only nearRel takes a distance (`withinRel = "within"`, and so on
    /// for every other relation); Coraine query_entities_geo_errors.
    #[test]
    fn a_distance_belongs_to_near_only() {
        for rel in [
            "within;maxDistance==100",
            "intersects;minDistance==1",
            "disjoint;maxDistance==5",
        ] {
            let mut params = HashMap::new();
            params.insert("georel".to_owned(), rel.to_owned());
            params.insert("geometry".to_owned(), "Point".to_owned());
            params.insert("coordinates".to_owned(), "[8,40]".to_owned());
            assert!(
                GeoQuery::from_params(&params).is_err(),
                "{rel} must be rejected"
            );
        }
    }

    /// 4.10 PositiveNumber is an RFC 8259 Number — "inf"/"Infinity" and an
    /// overflowing literal are not numbers, however happily f64 parses them.
    #[test]
    fn a_non_finite_distance_is_not_a_positive_number() {
        for rel in [
            "near;maxDistance==inf",
            "near;maxDistance==infinity",
            "near;minDistance==inf",
            "near;maxDistance==1e400",
            "near;maxDistance==NaN",
        ] {
            let mut params = HashMap::new();
            params.insert("georel".to_owned(), rel.to_owned());
            params.insert("geometry".to_owned(), "Point".to_owned());
            params.insert("coordinates".to_owned(), "[8,40]".to_owned());
            assert!(
                GeoQuery::from_params(&params).is_err(),
                "{rel} must be rejected"
            );
        }
    }

    /// Degenerate but well-formed GeoJSON (empty rings, empty coordinate
    /// arrays) reaches the predicates from both sides — a query 400s or
    /// evaluates, a stored target is a non-match. Neither may panic.
    #[test]
    fn degenerate_geometries_never_panic() {
        for gtype in [
            "Point",
            "LineString",
            "Polygon",
            "MultiPoint",
            "MultiPolygon",
        ] {
            let mut params = HashMap::new();
            params.insert("georel".to_owned(), "intersects".to_owned());
            params.insert("geometry".to_owned(), gtype.to_owned());
            params.insert("coordinates".to_owned(), "[]".to_owned());
            if let Ok(Some(g)) = GeoQuery::from_params(&params) {
                let _ = g.matches_geometry(&geoval("Point", json!([1, 1])));
                let _ = g.matches_geometry(&geoval("Polygon", json!([])));
            }
        }
        // degenerate TARGETS against an ordinary query
        let g = q("within", "Polygon", "[[[0,0],[4,0],[4,4],[0,4],[0,0]]]");
        for target in [
            geoval("Polygon", json!([])),
            geoval("LineString", json!([])),
            geoval("MultiPoint", json!([])),
            geoval("Point", json!([])),
            json!({"type": "Point"}),
            json!("not a geometry"),
        ] {
            let _ = g.matches_geometry(&target);
        }
    }

    /// 4.23: distance ordering skips rows whose ordering value is not a
    /// geometry rather than failing the query.
    #[test]
    fn order_distance_is_none_for_a_non_geometry() {
        let refg = parse_ref_geometry("Point", &json!([0.0, 0.0])).expect("ref");
        assert!(order_distance_m(&refg, &json!({"type": "Point"})).is_none());
        assert!(order_distance_m(&refg, &json!({"coordinates": [1, 1]})).is_none());
        assert!(order_distance_m(&refg, &json!(42)).is_none());
        assert!(
            order_distance_m(&refg, &geoval("Polygon", json!([[[0, 0], [1, 0]]]))).is_none(),
            "a malformed ring is not a distance"
        );
        let d = order_distance_m(&refg, &geoval("Point", json!([0.0, 1.0]))).expect("distance");
        assert!((d - DEG_M).abs() < 1.0, "one degree of latitude, got {d}");
    }

    /// The PostGIS push-down only owns the DEFAULT GeoProperty column: a
    /// geoquery on any other geoproperty must NOT produce a SQL spec (it is
    /// evaluated in memory instead), while the per-instance spec carries the
    /// expanded IRI for every geoproperty.
    #[test]
    fn only_the_default_geoproperty_is_pushed_down_to_sql() {
        let ctx = crate::test_core();
        let mut params = HashMap::new();
        params.insert("georel".to_owned(), "within".to_owned());
        params.insert("geometry".to_owned(), "Polygon".to_owned());
        params.insert(
            "coordinates".to_owned(),
            "[[[0,0],[4,0],[4,4],[0,4],[0,0]]]".to_owned(),
        );
        let g = GeoQuery::from_params(&params)
            .expect("parse")
            .expect("some");
        assert!(
            g.to_sql_spec(&ctx).is_some(),
            "default location pushes down"
        );
        assert_eq!(g.to_instance_spec(&ctx).1, LOCATION_IRI);

        params.insert("geoproperty".to_owned(), "operationSpace".to_owned());
        let g = GeoQuery::from_params(&params)
            .expect("parse")
            .expect("some");
        assert!(
            g.to_sql_spec(&ctx).is_none(),
            "a non-default geoproperty has no extracted column — no push-down"
        );
        let (_, iri) = g.to_instance_spec(&ctx);
        assert_ne!(iri, LOCATION_IRI);
        assert!(
            iri.starts_with("https://uri.etsi.org/ngsi-ld/"),
            "expanded, got {iri}"
        );
    }

    /// A stored TARGET that is not a valid geometry is a non-match, not a
    /// panic and not a match: reads over data written before the check must
    /// still answer.
    #[test]
    fn a_malformed_target_geometry_is_a_nonmatch() {
        let g = q("intersects", "Polygon", "[[[0,0],[2,0],[2,2],[0,2],[0,0]]]");
        for target in [
            geoval("Point", json!([1, 999])),
            geoval("Point", json!([1])),
            geoval("Polygon", json!([[[0, 0], [1, 0], [1, 1]]])),
            geoval("GeometryCollection", json!([])),
        ] {
            assert!(!g.matches_geometry(&target), "{target}");
        }
    }

    /// RFC 7946 3.1 puts no minimum on a multi-geometry, so an empty one is a
    /// geometry and reaches both sides of every relation. Neither the DE-9IM
    /// relate nor the metric distance may panic on it: an empty geometry
    /// touches nothing, so every relation but `disjoint` is a non-match.
    #[test]
    fn an_empty_geometry_relates_without_panicking() {
        let empties = [
            geoval("MultiPoint", json!([])),
            geoval("MultiLineString", json!([])),
            geoval("Polygon", json!([])),
            geoval("MultiPolygon", json!([])),
        ];
        for rel in [
            "intersects",
            "within",
            "contains",
            "overlaps",
            "equals",
            "near;maxDistance==1000000",
        ] {
            let g = q(rel, "Polygon", "[[[0,0],[2,0],[2,2],[0,2],[0,0]]]");
            for target in &empties {
                assert!(!g.matches_geometry(target), "{rel} vs {target}");
            }
            // and with the empty geometry as the REFERENCE side
            let g = q(rel, "MultiPoint", "[]");
            assert!(
                !g.matches_geometry(&geoval("Point", json!([1.0, 1.0]))),
                "{rel} with an empty reference"
            );
        }
        // disjoint is the complement: nothing intersects an empty geometry
        let g = q("disjoint", "Polygon", "[[[0,0],[2,0],[2,2],[0,2],[0,0]]]");
        for target in &empties {
            assert!(g.matches_geometry(target), "disjoint vs {target}");
        }
    }
}

#[cfg(test)]
mod clause_4_10_grammar {
    use super::*;
    use serde_json::json;

    fn params(rel: &str) -> HashMap<String, String> {
        let mut p = HashMap::new();
        p.insert("georel".to_owned(), rel.to_owned());
        p.insert("geometry".to_owned(), "Point".to_owned());
        p.insert("coordinates".to_owned(), "[8,40]".to_owned());
        p
    }

    /// 4.10 PositiveNumber: "excluding the 'minus' symbol and excluding the
    /// number 0" — a zero or negative distance is a grammar violation, 400.
    #[test]
    fn distance_must_be_a_positive_nonzero_number() {
        for rel in [
            "near;maxDistance==0",
            "near;maxDistance==-100",
            "near;minDistance==0",
            "near;minDistance==-0.5",
        ] {
            assert!(
                GeoQuery::from_params(&params(rel)).is_err(),
                "{rel} must be rejected"
            );
        }
        // spellings a float parse takes and RFC 8259 does not
        for rel in [
            "near;maxDistance==+5",
            "near;maxDistance==.5",
            "near;maxDistance==5.",
            "near;minDistance==05",
        ] {
            assert!(
                GeoQuery::from_params(&params(rel)).is_err(),
                "{rel} is not a JSON Number"
            );
        }
        // a positive number stays valid, an exponent included
        assert!(GeoQuery::from_params(&params("near;maxDistance==0.5")).is_ok());
        assert!(GeoQuery::from_params(&params("near;maxDistance==1e3")).is_ok());
    }

    /// 4.10 nearRel = nearOp andOp distance equal PositiveNumber — exactly
    /// ONE distance modifier; a second (or duplicate) one is not in the
    /// grammar.
    #[test]
    fn near_takes_exactly_one_distance_modifier() {
        assert!(GeoQuery::from_params(&params("near;maxDistance==5;minDistance==1")).is_err());
        assert!(GeoQuery::from_params(&params("near;maxDistance==5;maxDistance==7")).is_err());
    }

    /// 4.10: "Entities which do not convey the target GeoProperty of the
    /// query shall be considered as non-matching."
    #[test]
    fn missing_target_geoproperty_is_a_nonmatch() {
        let ctx = crate::test_core();
        let g = GeoQuery::from_params(&params("near;maxDistance==2000"))
            .unwrap()
            .unwrap();
        let doc = json!({
            "https://uri.etsi.org/ngsi-ld/default-context/temperature": [
                {"type": "Property", "value": 20}
            ]
        });
        assert!(!g.matches(&doc, &ctx), "no location => non-matching");
    }

    /// 4.7.1 through 4.10: `coordinates` expresses "the reference geometry",
    /// and a reference geometry is a GeoJSON Geometry — "meeting the syntax
    /// and restrictions mandated by IETF RFC 7946 \[8\] when representing a
    /// valid Geometry of the type specified" (4.7.2). A geometry outside the
    /// WGS84 range the format fixes is not one, and reaching PostGIS it is a
    /// `::geography` cast that errors rather than a 400.
    #[test]
    fn a_reference_geometry_is_a_valid_rfc_7946_geometry() {
        let ask = |gtype: &str, coords: &str| {
            let mut p = HashMap::new();
            p.insert("georel".to_owned(), "near;maxDistance==100".to_owned());
            p.insert("geometry".to_owned(), gtype.to_owned());
            p.insert("coordinates".to_owned(), coords.to_owned());
            GeoQuery::from_params(&p)
        };
        for (why, gtype, coords) in [
            ("latitude past the pole", "Point", "[0, 999]"),
            ("longitude past the antimeridian", "Point", "[181, 0]"),
            ("latitude just past the pole", "Point", "[0, -90.5]"),
            ("one-element position", "Point", "[1]"),
            ("position of strings", "Point", r#"["1", "2"]"#),
            ("nested where a position belongs", "Point", "[[1, 2]]"),
            ("one-position LineString", "LineString", "[[1, 2]]"),
            ("open ring", "Polygon", "[[[0,0],[1,0],[1,1]]]"),
            ("short ring", "Polygon", "[[[0,0],[1,0],[0,0]]]"),
            (
                "ring out of range",
                "Polygon",
                "[[[0,0],[1,0],[1,91],[0,0]]]",
            ),
            (
                "MultiPolygon nested one level short",
                "MultiPolygon",
                "[[[0,0],[1,0],[1,1],[0,0]]]",
            ),
        ] {
            let err = ask(gtype, coords).expect_err(why);
            assert!(
                matches!(err, NgsiError::BadRequestData(_)),
                "{why}: {err:?}"
            );
        }
        // the shapes RFC 7946 allows stay valid, edges of the range included
        for (gtype, coords) in [
            ("Point", "[17.1, 48.7]"),
            ("Point", "[-180, -90]"),
            ("Point", "[180, 90]"),
            ("Point", "[1, 2, 300]"),
            ("LineString", "[[1,2],[3,4]]"),
            ("Polygon", "[[[0,0],[1,0],[1,1],[0,0]]]"),
            ("MultiPolygon", "[[[[0,0],[1,0],[1,1],[0,0]]]]"),
        ] {
            assert!(ask(gtype, coords).is_ok(), "{gtype} {coords}");
        }
    }

    /// 4.10: no georel is no geo query, unless geometry or coordinates
    /// came without it.
    #[test]
    fn geometry_without_georel_is_refused() {
        assert!(matches!(GeoQuery::from_params(&HashMap::new()), Ok(None)));
        for k in ["geometry", "coordinates"] {
            let params = HashMap::from([(k.to_owned(), "Point".to_owned())]);
            assert!(GeoQuery::from_params(&params).is_err(), "{k}");
        }
    }
}

/// Every refusal of `from_params` once, and a `geoproperty` other than `location`.
#[cfg(test)]
mod edges {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn each_refusal_names_what_is_wrong() {
        let point = [("geometry", "Point"), ("coordinates", "[1,2]")];
        for (georel, extra, said) in [
            ("near;maxDistance==far", &point[..], "invalid maxDistance"),
            ("near;radius==1", &point[..], "invalid georel modifier"),
            (
                "near;minDistance==1;maxDistance==2",
                &point[..],
                "a single distance modifier",
            ),
            ("near", &point[..], "near requires"),
            ("within", &[][..], "requires geometry"),
            (
                "within",
                &[("geometry", "Circle"), ("coordinates", "[1,2]")][..],
                "invalid geometry",
            ),
            (
                "within",
                &[("geometry", "Point")][..],
                "requires coordinates",
            ),
            (
                "within",
                &[("geometry", "Point"), ("coordinates", "[1,")][..],
                "invalid coordinates",
            ),
            (
                "within",
                &[("geometry", "Point"), ("coordinates", "{}")][..],
                "must be a JSON array",
            ),
        ] {
            let mut p = params(extra);
            p.insert("georel".into(), georel.into());
            let err = GeoQuery::from_params(&p)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(err.contains(said), "{georel} {extra:?}: {err}");
        }
        assert_eq!(count_positions(&serde_json::json!("x")), 0);
    }

    #[test]
    fn a_named_geoproperty_is_the_one_read() {
        let gq = GeoQuery::from_params(&params(&[
            ("georel", "near;maxDistance==10"),
            ("geometry", "Point"),
            ("coordinates", "[1,2]"),
            ("geoproperty", "position"),
        ]))
        .expect("valid")
        .expect("a query");
        let ctx = crate::test_core();
        let at = |key: &str| {
            serde_json::json!({ ctx.expand_key(key): [{"type": "GeoProperty",
                "value": {"type": "Point", "coordinates": [1.0, 2.0]}}] })
        };
        assert!(gq.matches(&at("position"), &ctx));
        assert!(!gq.matches(&at("location"), &ctx));
    }
}
