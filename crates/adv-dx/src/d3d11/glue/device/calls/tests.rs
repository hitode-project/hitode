//! Initial-data layout runs on decoded values alone.
use super::*;
use crate::d3d11::caps::tests::fixture_report;

fn source(resource: Resource, row_pitch: u32) -> Result<Source, u32> {
    Source::new(resource, 0, row_pitch, 0).map_err(Error::hresult)
}

fn texture(format: i32, width: u32, height: u32) -> Resource {
    let report = fixture_report(FeatureLevel::L11_0);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: crate::d3d11::desc::Bind::SHADER,
        ..Default::default()
    };
    Resource::Texture(Texture::new_2d(desc, true, &report).unwrap())
}

#[test]
fn initial_data_drops_row_padding_and_asks_for_no_trailing_padding() {
    // DXGI_FORMAT_R8G8B8A8_UNORM, two texels a row.
    let layout = source(texture(28, 2, 3), 12).unwrap();
    assert_eq!(layout.bytes, 12 * 2 + 8);
    let bytes: Vec<u8> = (0..layout.bytes as u8).collect();
    let rows = [0..8, 12..20, 24..32].map(|row| bytes[row].to_vec());
    assert_eq!(layout.pack(&bytes), rows.concat());
}

#[test]
fn initial_data_counts_block_rows() {
    // DXGI_FORMAT_BC1_UNORM: 8 bytes for each 4x4 block.
    let layout = source(texture(71, 8, 8), 16).unwrap();
    assert_eq!(layout.bytes, 32);
}

#[test]
fn a_pitch_below_one_row_is_refused_unless_there_is_one_row() {
    for pitch in [7, u32::MAX] {
        assert_eq!(source(texture(28, 2, 3), pitch).err(), Some(0x80070057));
    }
    assert_eq!(source(texture(28, 2, 1), 0).unwrap().bytes, 8);
}
