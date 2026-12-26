#![cfg(feature = "media")]

use adv_device::media::{Decoder, Error};

fn pcm_wave() -> Vec<u8> {
    pcm_wave_of(400)
}

fn pcm_wave_of(samples: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8000u32.to_le_bytes());
    bytes.extend_from_slice(&16000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples * 2).to_le_bytes());
    for index in 0..samples {
        let value = if index % 2 == 0 { 4096i16 } else { -4096 };
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

#[test]
fn audio_only_media_decodes_once_and_finishes_at_source_time() {
    assert!(Decoder::available());
    assert!(matches!(
        Decoder::open_memory(vec![0; 32]),
        Err(Error::Decode(_))
    ));
    let mut decoder = Decoder::open_memory(pcm_wave()).unwrap();
    let info = decoder.info();
    assert!(info.video.is_none());
    let audio = info.audio.as_ref().unwrap();
    assert_eq!((audio.sample_rate, audio.channels), (8000, 1));
    let first = decoder.frame_at(0).unwrap();
    assert!(first.video.is_none());
    assert!(
        !first.ended,
        "reading EOF must not advance the source clock"
    );
    let pcm: Vec<_> = first
        .audio
        .iter()
        .flat_map(|frame| &frame.samples)
        .copied()
        .collect();
    assert_eq!(pcm.len(), 400);
    assert!(pcm.iter().all(|value| value.is_finite()));
    assert!(pcm.iter().any(|value| value.abs() > 0.1));
    let repeated = decoder.frame_at(0).unwrap();
    assert!(repeated.audio.is_empty());
    assert!(!repeated.ended);
    assert!(decoder.frame_at(50_000).unwrap().ended);
    decoder.seek(0).unwrap();
    let restarted = decoder.frame_at(0).unwrap();
    assert_eq!(
        restarted
            .audio
            .iter()
            .map(|frame| frame.samples.len())
            .sum::<usize>(),
        400
    );
    assert!(!restarted.ended);
}

#[test]
// spec: MEDIA-STREAM-3
fn audio_only_media_decodes_about_a_second_ahead() {
    // Three seconds at 8 kHz: the first request reads at least one second,
    // not the whole file, and the next one only tops the lead back up.
    let mut decoder = Decoder::open_memory(pcm_wave_of(24_000)).unwrap();
    let count = |update: adv_device::media::Update| -> usize {
        update.audio.iter().map(|frame| frame.samples.len()).sum()
    };
    let first = count(decoder.frame_at(0).unwrap());
    assert!((8_000..16_000).contains(&first), "{first}");
    let next = count(decoder.frame_at(500_000).unwrap());
    assert!(first + next >= 12_000 && first + next < 20_000, "{next}");
}

#[test]
#[ignore = "requires FFmpeg CLI to generate a synthetic MPEG-1 movie"]
fn synthetic_movie_decodes_video_pcm_seek_and_real_eof() {
    let ffmpeg = std::env::var_os("ADV_TEST_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/media-decoder-tests")
        .join(std::process::id().to_string());
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("synthetic.mpg");
    let output = std::process::Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=16x16:r=25:d=0.24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=32000:duration=0.24",
            "-c:v",
            "mpeg1video",
            "-g",
            "1",
            "-b:v",
            "200k",
            "-c:a",
            "mp2",
            "-b:a",
            "64k",
            "-shortest",
            "-f",
            "mpeg",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut decoder = Decoder::open_memory(std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(decoder.info().video.as_ref().unwrap().width, 16);
    assert_eq!(decoder.info().video.as_ref().unwrap().height, 16);
    assert!(decoder.info().audio.is_some());
    let mut video_count = 0;
    let mut first_video_pts = None;
    let mut audible = false;
    let mut ended = false;
    for time in (0..=1_000_000).step_by(20_000) {
        let update = decoder.frame_at(time).unwrap();
        for audio in &update.audio {
            assert!(audio.samples.iter().all(|sample| sample.is_finite()));
            audible |= audio.samples.iter().any(|sample| sample.abs() > 0.001);
        }
        if let Some(video) = update.video {
            first_video_pts.get_or_insert(video.pts_us);
            assert_eq!(
                (video.width, video.height, video.bgra().len()),
                (16, 16, 1024)
            );
            assert!(
                video
                    .bgra()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[0] < 20 && pixel[1] < 20 && pixel[2] > 220)
            );
            video_count += 1;
        }
        // A repeated time never repeats a picture; audio may top up its lead.
        let repeat = decoder.frame_at(time).unwrap();
        assert!(repeat.video.is_none());
        for audio in &repeat.audio {
            audible |= audio.samples.iter().any(|sample| sample.abs() > 0.001);
        }
        if update.ended {
            ended = true;
            break;
        }
    }
    assert!(
        video_count >= 2 && audible && ended,
        "video={video_count}, PCM={audible}, EOF={ended}"
    );
    assert!(decoder.stats().converted_frames >= 2);
    decoder.seek(0).unwrap();
    let restarted = decoder.frame_at(first_video_pts.unwrap()).unwrap();
    assert!(
        restarted.video.is_some(),
        "rewind must restore the first due frame"
    );
}

#[test]
// spec: MEDIA-STREAM-1
fn asf_rewind_restarts_at_the_first_packet() {
    // ffmpeg -f lavfi -i testsrc=size=32x16:rate=10 -f lavfi -i sine=frequency=440:sample_rate=22050
    // -t 1 -c:v wmv2 -g 5 -b:v 50k -c:a wmav2 -b:a 32k -ac 1 -f asf asf_movie.wmv
    let movie = include_bytes!("fixtures/asf_movie.wmv").to_vec();
    let mut decoder = Decoder::open_memory(movie).unwrap();
    let pass = |decoder: &mut Decoder| {
        let mut frames = Vec::new();
        for time in (0..=1_200_000).step_by(50_000) {
            let update = decoder.frame_at(time).unwrap();
            if let Some(video) = update.video {
                frames.push((video.pts_us, video.bgra().into_owned()));
            }
            if update.ended {
                break;
            }
        }
        frames
    };
    let first = pass(&mut decoder);
    assert!(first.len() >= 8, "{} frames", first.len());
    decoder.seek(0).unwrap();
    // A header read as packets, or a stale packet parser, corrupts or drops
    // frames until the next keyframe.
    assert!(pass(&mut decoder) == first);
}

// spec: MEDIA-STREAM-11
#[test]
fn movie_audio_decodes_half_second_ahead() {
    // 1 s ASF movie with 22050 Hz mono audio: a single request at t=0 must
    // decode ~500 ms ahead so mobile software video jitter cannot drain audio.
    let movie = include_bytes!("fixtures/asf_movie.wmv").to_vec();
    let mut decoder = Decoder::open_memory(movie).unwrap();
    let first = decoder.frame_at(0).unwrap();
    assert!(!first.audio_eof);
    let samples: usize = first.audio.iter().map(|frame| frame.samples.len()).sum();
    let last = first.audio.last().expect("expected decoded movie audio");
    let end_us = last.pts_us
        + last.samples.len() as u64 * 1_000_000
            / (u64::from(last.sample_rate) * u64::from(last.channels));
    assert!(
        end_us >= 500_000 && samples >= 8_000,
        "expected >= 500 ms audio frontier, got end_us={end_us} ({samples} samples)"
    );
    let tail = decoder.frame_at(800_000).unwrap();
    assert!(tail.audio_eof && !tail.ended && !tail.audio.is_empty());
    assert!(decoder.frame_at(900_000).unwrap().audio.is_empty());
    decoder.seek(0).unwrap();
    assert!(!decoder.frame_at(0).unwrap().audio_eof);
}

/// Two seconds of 44.1 kHz stereo at 16 bits, encoded losslessly by Windows'
/// own encoder: silence except for a noisy tone from 1.0 s to 1.5 s. The
/// silence shares one packet, so the decoder's packet of delay is 1.2 s here.
#[test]
fn lossless_movie_audio_keeps_its_place() {
    let clip = include_bytes!("fixtures/lossless.wma").to_vec();
    let mut decoder = Decoder::open_memory(clip).unwrap();
    assert_eq!(decoder.info().audio.as_ref().unwrap().codec, "wmalossless");
    let mut samples = Vec::new();
    for time in (0..=2_500_000).step_by(100_000) {
        let update = decoder.frame_at(time).unwrap();
        for frame in update.audio {
            let position = samples.len() as u64 / 2 * 1_000_000 / 44_100;
            assert!(
                frame.pts_us.abs_diff(position) <= 2_000,
                "{} at {position}",
                frame.pts_us
            );
            samples.extend(frame.samples);
        }
        if update.ended {
            break;
        }
    }
    assert_eq!(samples.len(), 88_200 * 2);
    let loud = |sample: &f32| sample.abs() > 0.001;
    let first = samples.iter().position(loud).unwrap() / 2;
    let last = samples.iter().rposition(loud).unwrap() / 2;
    assert!((44_100..44_110).contains(&first), "{first}");
    assert!((66_140..66_150).contains(&last), "{last}");
}
