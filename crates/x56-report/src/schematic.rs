//! Geometría normalizada del diagrama vectorial de Stick y Throttle.
//!
//! Replica (sin depender de `egui`) los IDs y posiciones normalizadas definidas en
//! `x56-gui/src/tabs/programming.rs` (`get_device_schematic_nodes`). Las coordenadas están
//! en el rango `0.0..1.0` respecto al ancho/alto del lienzo de cada dispositivo.

use x56_core::DeviceKind;

/// Nodo del diagrama (botón o control) con su posición normalizada.
#[derive(Debug, Clone)]
pub struct SchematicNode {
    pub id: &'static str,
    pub norm_x: f32,
    pub norm_y: f32,
    pub radius: f32,
    pub is_rect: bool,
    pub rect_w: f32,
    pub rect_h: f32,
}

fn node(id: &'static str, norm_x: f32, norm_y: f32, radius: f32) -> SchematicNode {
    SchematicNode {
        id,
        norm_x,
        norm_y,
        radius,
        is_rect: false,
        rect_w: 0.0,
        rect_h: 0.0,
    }
}

fn rect_node(
    id: &'static str,
    norm_x: f32,
    norm_y: f32,
    radius: f32,
    rect_w: f32,
    rect_h: f32,
) -> SchematicNode {
    SchematicNode {
        id,
        norm_x,
        norm_y,
        radius,
        is_rect: true,
        rect_w,
        rect_h,
    }
}

/// Nodos del diagrama de la palanca (Stick), en orden estable de numeración `S1..`.
pub fn stick_nodes() -> Vec<SchematicNode> {
    vec![
        node("stick_pov_up", 0.330, 0.198, 12.0),
        node("stick_pov_right", 0.362, 0.242, 12.0),
        node("stick_pov_down", 0.330, 0.286, 12.0),
        node("stick_pov_left", 0.298, 0.242, 12.0),
        node("stick_btn_a", 0.415, 0.138, 24.0),
        node("stick_h1_up", 0.525, 0.077, 12.0),
        node("stick_h1_right", 0.557, 0.121, 12.0),
        node("stick_h1_down", 0.525, 0.165, 12.0),
        node("stick_h1_left", 0.493, 0.121, 12.0),
        node("stick_btn_b", 0.662, 0.106, 22.0),
        node("stick_h2_up", 0.630, 0.241, 12.0),
        node("stick_h2_right", 0.662, 0.285, 12.0),
        node("stick_h2_down", 0.630, 0.329, 12.0),
        node("stick_h2_left", 0.598, 0.285, 12.0),
        rect_node("stick_trigger", 0.500, 0.420, 16.0, 54.0, 26.0),
        node("stick_btn_c", 0.440, 0.560, 20.0),
        rect_node("stick_pinkie", 0.500, 0.700, 16.0, 64.0, 26.0),
        node("stick_btn_d", 0.570, 0.840, 22.0),
    ]
}

/// Nodos del diagrama del acelerador (Throttle), en orden estable de numeración `T1..`.
pub fn throttle_nodes() -> Vec<SchematicNode> {
    vec![
        node("thr_scroll_fwd", 0.1169, 0.2042, 14.0),
        node("thr_scroll_bck", 0.1169, 0.3244, 14.0),
        node("thr_k1_up", 0.1992, 0.2029, 14.0),
        node("thr_k1_down", 0.1992, 0.3308, 14.0),
        node("thr_btn_i", 0.4107, 0.2337, 22.0),
        node("thr_btn_h", 0.5039, 0.2337, 22.0),
        rect_node("thr_sld", 0.5034, 0.3671, 14.0, 52.0, 30.0),
        rect_node("thr_btn_e", 0.4929, 0.4957, 14.0, 34.0, 34.0),
        node("thr_ministick_push", 0.3400, 0.4600, 20.0),
        node("thr_rty_f_push", 0.6314, 0.1494, 28.0),
        node("thr_rty_g_push", 0.6314, 0.3443, 28.0),
        node("thr_h3_up", 0.5887, 0.4596, 12.0),
        node("thr_h3_right", 0.6155, 0.4996, 12.0),
        node("thr_h3_down", 0.5887, 0.5396, 12.0),
        node("thr_h3_left", 0.5619, 0.4996, 12.0),
        node("thr_h4_up", 0.5489, 0.6052, 12.0),
        node("thr_h4_right", 0.5757, 0.6452, 12.0),
        node("thr_h4_down", 0.5489, 0.6852, 12.0),
        node("thr_h4_left", 0.5221, 0.6452, 12.0),
        node("thr_sw_13", 0.8771, 0.2822, 15.0),
        node("thr_sw_14", 0.8771, 0.3811, 15.0),
        node("thr_sw_11", 0.7949, 0.3961, 15.0),
        node("thr_sw_12", 0.7949, 0.4951, 15.0),
        node("thr_sw_9", 0.8771, 0.5480, 15.0),
        node("thr_sw_10", 0.8771, 0.6470, 15.0),
        node("thr_sw_7", 0.7949, 0.6619, 15.0),
        node("thr_sw_8", 0.7949, 0.7609, 15.0),
        node("thr_sw_1", 0.2924, 0.8142, 15.0),
        node("thr_sw_2", 0.2924, 0.9200, 15.0),
        node("thr_sw_3", 0.4619, 0.8142, 15.0),
        node("thr_sw_4", 0.4619, 0.9200, 15.0),
        node("thr_sw_5", 0.6314, 0.8142, 15.0),
        node("thr_sw_6", 0.6314, 0.9200, 15.0),
    ]
}

/// Mapa de `button_id` -> etiqueta de nodo (`S1..`, `T1..`) para la leyenda/tabla.
pub fn node_label_map() -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for (i, n) in stick_nodes().iter().enumerate() {
        map.insert(n.id.to_string(), format!("S{}", i + 1));
    }
    for (i, n) in throttle_nodes().iter().enumerate() {
        map.insert(n.id.to_string(), format!("T{}", i + 1));
    }
    map
}

/// Devuelve la etiqueta de nodo de un botón, o `None` si no aparece en el diagrama.
pub fn node_label_for(id: &str) -> Option<String> {
    node_label_map().get(id).cloned()
}

/// Nodos correspondientes a un dispositivo.
pub fn nodes_for(device: DeviceKind) -> Vec<SchematicNode> {
    match device {
        DeviceKind::Stick => stick_nodes(),
        DeviceKind::Throttle => throttle_nodes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_counts_match_gui_schematic() {
        assert_eq!(stick_nodes().len(), 18);
        // El reporte añade `thr_ministick_push` (ausente en la réplica de la GUI).
        assert_eq!(throttle_nodes().len(), 33);
    }

    #[test]
    fn labels_are_unique_and_ordered() {
        let map = node_label_map();
        assert!(map.contains_key("stick_trigger"));
        assert_eq!(map.get("stick_trigger").map(String::as_str), Some("S15"));
        assert_eq!(
            map.get("thr_ministick_push").map(String::as_str),
            Some("T9")
        );
        assert_eq!(map.get("thr_sw_1").map(String::as_str), Some("T28"));
    }
}
