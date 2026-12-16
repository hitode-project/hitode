//! Touch coordinates in the presented frame, shared by mobile hosts.
use crate::Scaling;

#[derive(Clone, Copy, Debug)]
pub enum TouchAction {
    Down,
    Move,
    Up,
    Cancel,
}
pub fn position(client: (u32, u32), canvas: (u32, u32), scaling: Scaling, x: f32, y: f32) -> u32 {
    position_in(
        scaling.rectangle((client.0 as f64, client.1 as f64), canvas),
        canvas,
        x,
        y,
    )
}
pub(crate) fn position_in(rectangle: [f64; 4], canvas: (u32, u32), x: f32, y: f32) -> u32 {
    let [left, top, width, height] = rectangle;
    let x = ((f64::from(x) - left) * f64::from(canvas.0) / width.max(1.0))
        .floor()
        .clamp(0.0, f64::from(canvas.0.saturating_sub(1))) as u16;
    let y = ((f64::from(y) - top) * f64::from(canvas.1) / height.max(1.0))
        .floor()
        .clamp(0.0, f64::from(canvas.1.saturating_sub(1))) as u16;
    u32::from(x) | u32::from(y) << 16
}
/// Client pixels per canvas pixel along each axis of the presented frame.
pub fn magnification(client: (u32, u32), canvas: (u32, u32), scaling: Scaling) -> (f32, f32) {
    magnification_in(
        scaling.rectangle((client.0 as f64, client.1 as f64), canvas),
        canvas,
    )
}
pub(crate) fn magnification_in(rectangle: [f64; 4], canvas: (u32, u32)) -> (f32, f32) {
    let [_, _, width, height] = rectangle;
    (
        (width / f64::from(canvas.0.max(1))) as f32,
        (height / f64::from(canvas.1.max(1))) as f32,
    )
}

/// The client point at the centre of canvas pixel `(x, y)`.
pub fn client_point(
    client: (u32, u32),
    canvas: (u32, u32),
    scaling: Scaling,
    x: f32,
    y: f32,
) -> (f32, f32) {
    client_point_in(
        scaling.rectangle((client.0 as f64, client.1 as f64), canvas),
        canvas,
        x,
        y,
    )
}
pub(crate) fn client_point_in(
    rectangle: [f64; 4],
    canvas: (u32, u32),
    x: f32,
    y: f32,
) -> (f32, f32) {
    let [left, top, ..] = rectangle;
    let (sx, sy) = magnification_in(rectangle, canvas);
    (left as f32 + (x + 0.5) * sx, top as f32 + (y + 0.5) * sy)
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: AND-APP-11
    #[test]
    fn touch_uses_the_presented_rectangle_and_clamps_letterbox() {
        assert_eq!(
            position((1920, 1080), (640, 480), Scaling::Fit, 240., 0.),
            0
        );
        assert_eq!(
            position((1920, 1080), (640, 480), Scaling::Fit, 1680., 1080.),
            639 | 479 << 16
        );
        assert_eq!(
            position((1920, 1080), (640, 480), Scaling::Integer, 320., 60.),
            0
        );
        assert_eq!(
            position((1920, 1080), (640, 480), Scaling::Integer, 960., 540.),
            320 | 240 << 16
        );
        assert_eq!(
            position((1920, 1080), (640, 480), Scaling::Stretch, 960., 540.),
            320 | 240 << 16
        );
        let custom = Scaling::Custom {
            aspect: 1600,
            zoom: 800,
        };
        // 1920x1080 with 16:10 at 80% -> 1382x864 centered at (269, 108).
        assert_eq!(position((1920, 1080), (640, 480), custom, 269., 108.), 0);
        assert_eq!(
            position((1920, 1080), (640, 480), custom, 269. + 1382., 108. + 864.),
            639 | 479 << 16
        );
        let (cx, cy) = client_point((1920, 1080), (640, 480), custom, 320., 240.);
        assert_eq!(
            position((1920, 1080), (640, 480), custom, cx, cy),
            320 | 240 << 16
        );
    }
    #[test]
    fn client_points_invert_positions() {
        let (x, y) = client_point((1920, 1080), (640, 480), Scaling::Fit, 320., 240.);
        assert_eq!(
            position((1920, 1080), (640, 480), Scaling::Fit, x, y),
            320 | 240 << 16
        );
        assert_eq!(
            magnification((1920, 1080), (640, 480), Scaling::Fit),
            (2.25, 2.25)
        );
    }
    #[test]
    fn fill_maps_through_the_scaled_canvas_crop() {
        // 4:3 in 20:9: the scaled canvas is 300 px taller than the view,
        // so the top of the view is canvas row 48 and its centre is row 120.
        assert_eq!(
            position((2000, 900), (320, 240), Scaling::Fill, 1000., 0.),
            160 | 48 << 16
        );
        assert_eq!(
            position((2000, 900), (320, 240), Scaling::Fill, 1000., 450.),
            160 | 120 << 16
        );
        let (x, y) = client_point((2000, 900), (320, 240), Scaling::Fill, 160., 120.);
        assert_eq!(
            position((2000, 900), (320, 240), Scaling::Fill, x, y),
            160 | 120 << 16
        );
    }
}
