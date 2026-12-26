//! Checks an uploaded file from its bytes alone and drops what a photo says about where and how it
//! was taken. Nothing is decoded, so a small file that claims to be huge costs nothing.

const MAX_PHOTO_BYTES: usize = 1024 * 1024;
const MAX_VOICE_BYTES: usize = 512 * 1024;
pub(super) const MAX_UPLOAD_BYTES: usize = MAX_PHOTO_BYTES;
const MAX_PHOTO_SIDE: u32 = 1920;
const MAX_VOICE_MS: u64 = 60_000;
/// Progressive photos repeat a full decoding pass per scan. Encoders use about ten.
const MAX_JPEG_SCANS: usize = 64;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SIGNATURE: &[u8] = &[0xFF, 0xD8, 0xFF];
const OGG_SIGNATURE: &[u8] = b"OggS";

const OPUS_SAMPLES_PER_MS: u64 = 48;
/// 120 ms, the most one Opus packet may hold.
const MAX_PACKET_SAMPLES: u64 = 5760;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MediaError {
	WrongType,
	TooBig,
	Damaged,
	TooLarge,
	TooLong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
	Photo { width: u16, height: u16 },
	Voice { length_ms: u16 },
}

#[derive(Debug)]
pub(super) struct Media {
	pub(super) content_type: &'static str,
	pub(super) shape: Shape,
	pub(super) bytes: Vec<u8>,
}

pub(super) fn parse(bytes: &[u8]) -> Result<Media, MediaError> {
	if bytes.starts_with(OGG_SIGNATURE) {
		if bytes.len() > MAX_VOICE_BYTES {
			return Err(MediaError::TooBig);
		}
		return Ok(Media {
			content_type: "audio/ogg",
			shape: voice(bytes)?,
			bytes: bytes.to_vec(),
		});
	}
	let (content_type, clean): (_, fn(&[u8]) -> _) = if bytes.starts_with(PNG_SIGNATURE) {
		("image/png", clean_png)
	} else if bytes.starts_with(JPEG_SIGNATURE) {
		("image/jpeg", clean_jpeg)
	} else {
		return Err(MediaError::WrongType);
	};
	if bytes.len() > MAX_PHOTO_BYTES {
		return Err(MediaError::TooBig);
	}
	let (shape, bytes) = clean(bytes)?;
	Ok(Media {
		content_type,
		shape,
		bytes,
	})
}

struct Reader<'a> {
	bytes: &'a [u8],
}

impl<'a> Reader<'a> {
	fn take(&mut self, count: usize) -> Result<&'a [u8], MediaError> {
		let (taken, rest) = self
			.bytes
			.split_at_checked(count)
			.ok_or(MediaError::Damaged)?;
		self.bytes = rest;
		Ok(taken)
	}

	fn array<const N: usize>(&mut self) -> Result<[u8; N], MediaError> {
		let taken = self.take(N)?;
		Ok(taken.try_into().expect("take returns what was asked for"))
	}

	fn u8(&mut self) -> Result<u8, MediaError> {
		self.array().map(|[byte]| byte)
	}

	fn u16(&mut self) -> Result<u16, MediaError> {
		self.array().map(u16::from_be_bytes)
	}

	fn u32(&mut self) -> Result<u32, MediaError> {
		self.array().map(u32::from_be_bytes)
	}
}

fn photo(width: u32, height: u32) -> Result<Shape, MediaError> {
	if width == 0 || height == 0 {
		return Err(MediaError::Damaged);
	}
	if width.max(height) > MAX_PHOTO_SIDE {
		return Err(MediaError::TooLarge);
	}
	let side = |side| u16::try_from(side).map_err(|_| MediaError::TooLarge);
	Ok(Shape::Photo {
		width: side(width)?,
		height: side(height)?,
	})
}

fn clean_png(bytes: &[u8]) -> Result<(Shape, Vec<u8>), MediaError> {
	let mut reader = Reader { bytes };
	let mut clean = Vec::with_capacity(bytes.len());
	clean.extend_from_slice(reader.take(PNG_SIGNATURE.len())?);
	let mut shape = None;
	let mut has_pixels = false;
	loop {
		let start = reader.bytes;
		let length = reader.u32()? as usize;
		let name = reader.take(4)?;
		let data = reader.take(length)?;
		reader.take(4)?;
		match (name, shape) {
			(b"IHDR", None) if length == 13 => {
				let mut header = Reader { bytes: data };
				shape = Some(photo(header.u32()?, header.u32()?)?);
			}
			(b"IHDR", _) | (_, None) => return Err(MediaError::Damaged),
			(b"IEND", _) if length != 0 || !has_pixels => {
				return Err(MediaError::Damaged);
			}
			(b"IDAT", _) => has_pixels = true,
			(b"IEND" | b"PLTE" | b"tRNS" | b"sRGB" | b"gAMA", _) => {}
			_ => continue,
		}
		clean.extend_from_slice(&start[..start.len() - reader.bytes.len()]);
		if let (b"IEND", Some(shape)) = (name, shape) {
			return Ok((shape, clean));
		}
	}
}

fn clean_jpeg(bytes: &[u8]) -> Result<(Shape, Vec<u8>), MediaError> {
	const SOF0: u8 = 0xC0;
	const SOF2: u8 = 0xC2;
	const DHT: u8 = 0xC4;
	const EOI: u8 = 0xD9;
	const SOS: u8 = 0xDA;
	const DQT: u8 = 0xDB;
	const DRI: u8 = 0xDD;
	const APP0: u8 = 0xE0;
	const APP14: u8 = 0xEE;
	const APP15: u8 = 0xEF;
	const COM: u8 = 0xFE;

	let mut reader = Reader { bytes };
	let mut clean = Vec::with_capacity(bytes.len());
	clean.extend_from_slice(reader.take(2)?);
	let mut shape = None;
	let mut scans = 0;
	loop {
		if reader.u8()? != 0xFF {
			return Err(MediaError::Damaged);
		}
		let mut marker = reader.u8()?;
		while marker == 0xFF {
			marker = reader.u8()?;
		}
		if marker == EOI {
			clean.extend_from_slice(&[0xFF, EOI]);
			return match shape {
				Some(shape) if scans > 0 => Ok((shape, clean)),
				_ => Err(MediaError::Damaged),
			};
		}
		let length = reader.u16()?;
		let data = reader.take(
			usize::from(length)
				.checked_sub(2)
				.ok_or(MediaError::Damaged)?,
		)?;
		match marker {
			SOF0..=SOF2 if shape.is_none() => {
				let mut header = Reader { bytes: data };
				let precision = header.u8()?;
				let (height, width) = (header.u16()?, header.u16()?);
				let components = header.u8()?;
				if precision != 8
					|| !matches!(components, 1 | 3 | 4)
					|| header.bytes.len() != usize::from(components) * 3
				{
					return Err(MediaError::Damaged);
				}
				shape = Some(photo(width.into(), height.into())?);
			}
			SOS if shape.is_some() && scans < MAX_JPEG_SCANS => scans += 1,
			DHT | DQT | DRI => {}
			// Says how the colors are stored, without which some photos show wrong ones.
			APP14 if data.len() == 12 && data.starts_with(b"Adobe") => {}
			APP0..=APP15 | COM => continue,
			_ => return Err(MediaError::Damaged),
		}
		clean.extend_from_slice(&[0xFF, marker]);
		clean.extend_from_slice(&length.to_be_bytes());
		clean.extend_from_slice(data);
		if marker == SOS {
			// Inside a scan 0xFF only counts as a marker before something other than 0 or a restart.
			let end = reader
				.bytes
				.windows(2)
				.position(|pair| pair[0] == 0xFF && !matches!(pair[1], 0 | 0xD0..=0xD7))
				.ok_or(MediaError::Damaged)?;
			clean.extend_from_slice(reader.take(end)?);
		}
	}
}

fn voice(bytes: &[u8]) -> Result<Shape, MediaError> {
	const CONTINUED: u8 = 1;
	const FIRST: u8 = 2;
	const LAST: u8 = 4;

	let mut reader = Reader { bytes };
	let mut stream = None;
	let mut packet = Vec::new();
	let mut packet_open = false;
	let mut packets = 0;
	let mut skipped = 0;
	let mut samples = 0;
	let mut ended = false;
	while !reader.bytes.is_empty() {
		if reader.take(OGG_SIGNATURE.len())? != OGG_SIGNATURE || reader.u8()? != 0 {
			return Err(MediaError::Damaged);
		}
		let flags = reader.u8()?;
		reader.take(8)?;
		let serial = reader.array::<4>()?;
		reader.take(8)?;
		if ended
			|| (flags & FIRST != 0) != stream.is_none()
			|| *stream.get_or_insert(serial) != serial
			|| (flags & CONTINUED != 0) != packet_open
		{
			return Err(MediaError::Damaged);
		}
		ended = flags & LAST != 0;
		let segments = reader.u8()?;
		for &length in reader.take(segments.into())? {
			packet.extend_from_slice(reader.take(length.into())?);
			packet_open = length == u8::MAX;
			if packet_open {
				continue;
			}
			match packets {
				0 => skipped = opus_pre_skip(&packet)?,
				1 if packet.starts_with(b"OpusTags") => {}
				1 => return Err(MediaError::Damaged),
				_ => samples += opus_samples(&packet)?,
			}
			packets += 1;
			packet.clear();
		}
	}
	let samples = samples
		.checked_sub(skipped)
		.filter(|samples| *samples > 0 && !packet_open)
		.ok_or(MediaError::Damaged)?;
	// The last packet is padded to a whole frame, which takes a full recording just past the limit.
	if samples > MAX_VOICE_MS * OPUS_SAMPLES_PER_MS + MAX_PACKET_SAMPLES {
		return Err(MediaError::TooLong);
	}
	let length_ms = samples.div_ceil(OPUS_SAMPLES_PER_MS).min(MAX_VOICE_MS);
	Ok(Shape::Voice {
		length_ms: u16::try_from(length_ms).map_err(|_| MediaError::TooLong)?,
	})
}

/// The samples a player drops from the start.
fn opus_pre_skip(packet: &[u8]) -> Result<u64, MediaError> {
	let mut reader = Reader { bytes: packet };
	if !packet.starts_with(b"OpusHead") {
		return Err(MediaError::WrongType);
	}
	reader.take(8)?;
	let version = reader.u8()?;
	let channels = reader.u8()?;
	let pre_skip = reader.array().map(u16::from_le_bytes)?;
	reader.take(6)?;
	let mapping = reader.u8()?;
	if version >> 4 != 0 || !matches!(channels, 1 | 2) || mapping != 0 {
		return Err(MediaError::WrongType);
	}
	Ok(pre_skip.into())
}

/// How long one packet plays, which its first byte tells (RFC 6716, section 3.1).
fn opus_samples(packet: &[u8]) -> Result<u64, MediaError> {
	let mut reader = Reader { bytes: packet };
	let head = reader.u8()?;
	let step = usize::from(head >> 3 & 3);
	let frame = match head >> 3 {
		0..12 => [480, 960, 1920, 2880][step],
		12..16 => [480, 960][step & 1],
		_ => [120, 240, 480, 960][step],
	};
	let frames = match head & 3 {
		0 => 1,
		1 | 2 => 2,
		_ => u64::from(reader.u8()? & 0x3F),
	};
	match frame * frames {
		samples @ 1..=MAX_PACKET_SAMPLES => Ok(samples),
		_ => Err(MediaError::Damaged),
	}
}

#[cfg(test)]
pub(super) mod samples {
	pub(crate) const SECRET: &[u8] = b"GPS 52.3702 4.8952";

	fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
		let length = u32::try_from(data.len()).expect("test step");
		[&length.to_be_bytes(), &name[..], data, &[0; 4]].concat()
	}

	pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
		let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
		[
			super::PNG_SIGNATURE.to_vec(),
			chunk(b"IHDR", &[&size[..], &[8, 2, 0, 0, 0]].concat()),
			chunk(b"eXIf", SECRET),
			chunk(b"tEXt", SECRET),
			chunk(b"IDAT", b"pixels"),
			chunk(b"IEND", b""),
			SECRET.to_vec(),
		]
		.concat()
	}

	pub(super) fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
		let length = u16::try_from(data.len() + 2).expect("test step");
		[&[0xFF, marker], &length.to_be_bytes()[..], data].concat()
	}

	pub(crate) fn jpeg(width: u16, height: u16) -> Vec<u8> {
		let size = [height.to_be_bytes(), width.to_be_bytes()].concat();
		let frame = [&[8], &size[..], &[1, 1, 0x11, 0]].concat();
		[
			vec![0xFF, 0xD8],
			segment(0xE0, b"JFIF\0"),
			segment(0xE1, &[b"Exif\0\0", SECRET].concat()),
			segment(0xFE, SECRET),
			segment(0xEE, b"Adobe\0\x64\0\0\0\0\x01"),
			segment(0xDB, &[1; 65]),
			segment(0xC0, &frame),
			segment(0xDA, &[1, 1, 0, 0, 63, 0]),
			b"pix\xFF\0els\xFF\xD0more".to_vec(),
			segment(0xE1, SECRET),
			vec![0xFF, 0xD9],
			SECRET.to_vec(),
		]
		.concat()
	}

	pub(super) fn page(flags: u8, packets: &[&[u8]]) -> Vec<u8> {
		let lacing = packets
			.iter()
			.map(|packet| u8::try_from(packet.len()).expect("test step"))
			.collect::<Vec<_>>();
		let count = u8::try_from(lacing.len()).expect("test step");
		[
			b"OggS\0",
			&[flags][..],
			&[0; 8],
			b"voic",
			&[0; 8],
			&[count],
			&lacing,
			&packets.concat(),
		]
		.concat()
	}

	/// Packets of 20 ms, with 6.5 ms of the first to skip.
	pub(crate) fn voice(packets: usize) -> Vec<u8> {
		let packet = [0x78, 1, 2, 3];
		let mut pages = [
			page(2, &[b"OpusHead\x01\x01\x38\x01\x80\xBB\0\0\0\0\0"]),
			page(0, &[b"OpusTags\0\0\0\0\0\0\0\0"]),
		]
		.concat();
		for start in (0..packets).step_by(200) {
			let count = (packets - start).min(200);
			pages.extend(page(0, &vec![&packet[..]; count]));
		}
		pages
	}
}

#[cfg(test)]
mod tests {
	use super::{
		MediaError, Shape, parse,
		samples::{SECRET, jpeg, page, png, segment, voice},
	};

	fn refused(bytes: &[u8]) -> MediaError {
		parse(bytes).expect_err("refused")
	}

	fn holds(bytes: &[u8], part: &[u8]) -> bool {
		bytes.windows(part.len()).any(|window| window == part)
	}

	#[test]
	fn photos_keep_their_pixels_and_lose_the_rest() {
		for (bytes, content_type) in
			[(png(1920, 2), "image/png"), (jpeg(1920, 2), "image/jpeg")]
		{
			assert!(holds(&bytes, SECRET));
			let photo = parse(&bytes).expect("a photo");
			let shape = Shape::Photo {
				width: 1920,
				height: 2,
			};
			assert_eq!((photo.content_type, photo.shape), (content_type, shape));
			assert!(!holds(&photo.bytes, SECRET) && !holds(&photo.bytes, b"Exif"));
			assert!(holds(&photo.bytes, b"pix"));
			let again = parse(&photo.bytes).expect("still a photo");
			assert_eq!(again.bytes, photo.bytes);
		}
		let photo = parse(&jpeg(9, 9)).expect("a photo").bytes;
		assert!(holds(&photo, b"pix\xFF\0els\xFF\xD0more\xFF\xD9"));
		assert!(holds(&photo, b"Adobe"));
	}

	#[test]
	fn huge_photos_are_refused_by_their_header() {
		assert_eq!(refused(&png(u32::MAX, u32::MAX)), MediaError::TooLarge);
		assert_eq!(refused(&png(1921, 1)), MediaError::TooLarge);
		assert_eq!(refused(&jpeg(1, 1921)), MediaError::TooLarge);
		assert_eq!(refused(&png(0, 1)), MediaError::Damaged);
		let mut heavy = png(1, 1);
		heavy.resize(1024 * 1024 + 1, 0);
		assert_eq!(refused(&heavy), MediaError::TooBig);
	}

	#[test]
	fn only_known_types_pass() {
		for bytes in [&b""[..], b"GIF89a", b"RIFF\0\0\0\0WEBP", b"<svg>", b"MZ"] {
			assert_eq!(refused(bytes), MediaError::WrongType);
		}
		assert_eq!(
			refused(&page(2, &[b"\x01vorbis\0\0\0\0\0\0\0\0\0\0\0\0"])),
			MediaError::WrongType
		);
	}

	#[test]
	fn cut_or_odd_files_never_panic() {
		for whole in [png(4, 4), jpeg(4, 4), voice(3)] {
			for end in 0..whole.len() {
				let _ = parse(&whole[..end]);
			}
			for at in 0..whole.len() {
				for value in [0, 1, 0x7F, 0xFF] {
					let mut odd = whole.clone();
					odd[at] = value;
					let _ = parse(&odd);
				}
			}
		}
		let two_frames = [
			&jpeg(4, 4)[..2],
			&segment(0xC0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]),
			&jpeg(4, 4)[2..],
		]
		.concat();
		assert_eq!(refused(&two_frames), MediaError::Damaged);
	}

	#[test]
	fn voice_length_comes_from_its_packets() {
		let length = |packets| match parse(&voice(packets)).map(|voice| voice.shape) {
			Ok(Shape::Voice { length_ms }) => Ok(length_ms),
			Ok(shape) => panic!("{shape:?}"),
			Err(error) => Err(error),
		};
		assert_eq!(length(0), Err(MediaError::Damaged));
		assert_eq!(length(50), Ok(994));
		assert_eq!(length(3000), Ok(59_994));
		assert_eq!(length(3001), Ok(60_000));
		assert_eq!(length(3100), Err(MediaError::TooLong));
	}

	#[test]
	fn voice_must_be_one_whole_stream() {
		let whole = voice(3);
		assert_eq!(refused(&whole[..whole.len() - 1]), MediaError::Damaged);
		let chained = [voice(3), voice(3)].concat();
		assert_eq!(refused(&chained), MediaError::Damaged);
		let after_the_end = [voice(3), page(4, &[]), page(0, &[&[0x78]])].concat();
		assert_eq!(refused(&after_the_end), MediaError::Damaged);
		// 48 frames of 60 ms in one packet.
		let stuffed = [voice(3), page(0, &[&[0x1B, 48]])].concat();
		assert_eq!(refused(&stuffed), MediaError::Damaged);
	}
}
