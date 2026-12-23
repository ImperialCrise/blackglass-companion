//! Small pictures for the Mac: album covers and application logos.

use windows::core::{Interface, Result, GUID};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};
use windows::Win32::Foundation::{E_FAIL, HGLOBAL};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream};
use windows::Win32::System::Com::{CoCreateInstance, IStream, CLSCTX_INPROC_SERVER, STATFLAG_NONAME, STATSTG};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

const MAX_SOURCE: u64 = 12 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;

#[derive(Clone, Copy, PartialEq)]
pub enum Format {
    Jpeg,
    /// Keeps what is transparent
    Png,
}

pub fn read(source: &IRandomAccessStreamReference) -> Result<Vec<u8>> {
    let stream = source.OpenReadAsync()?.get()?;
    let size = stream.Size()?;
    if size == 0 || size > MAX_SOURCE {
        return Err(E_FAIL.into());
    }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    let count = reader.LoadAsync(size as u32)?.get()?;
    let mut bytes = vec![0; count as usize];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

/// Fits the picture in a square of this side. The thread must have started COM.
pub fn shrink(bytes: &[u8], side: u32, format: Format) -> Result<Vec<u8>> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let input = factory.CreateStream()?;
        input.InitializeFromMemory(bytes)?;
        let frame = factory.CreateDecoderFromStream(&input, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?.GetFrame(0)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return Err(E_FAIL.into());
        }
        let largest = width.max(height).max(side);
        let (width, height) = ((width * side / largest).max(1), (height * side / largest).max(1));

        let (container, pixels): (GUID, GUID) = match format {
            Format::Jpeg => (GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR),
            Format::Png => (GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA),
        };
        let converted = factory.CreateFormatConverter()?;
        converted.Initialize(&frame, &pixels, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let scaler = factory.CreateBitmapScaler()?;
        scaler.Initialize(&converted, width, height, WICBitmapInterpolationModeFant)?;

        let output: IStream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = factory.CreateEncoder(&container, std::ptr::null())?;
        encoder.Initialize(&output, WICBitmapEncoderNoCache)?;
        let mut target = None;
        encoder.CreateNewFrame(&mut target, std::ptr::null_mut())?;
        let target = target.ok_or(E_FAIL)?;
        target.Initialize(None)?;
        target.SetSize(width, height)?;
        let mut chosen = pixels;
        target.SetPixelFormat(&mut chosen)?;
        target.WriteSource(&scaler.cast::<IWICBitmapSource>()?, std::ptr::null())?;
        target.Commit()?;
        encoder.Commit()?;

        let mut about = STATSTG::default();
        output.Stat(&mut about, STATFLAG_NONAME)?;
        let memory = GetHGlobalFromStream(&output)?;
        let start = GlobalLock(memory) as *const u8;
        if start.is_null() {
            return Err(E_FAIL.into());
        }
        let result = std::slice::from_raw_parts(start, about.cbSize as usize).to_vec();
        let _ = GlobalUnlock(memory);
        Ok(result)
    }
}

/// For a JSON message; nothing when the picture cannot be read
pub fn small(source: &IRandomAccessStreamReference, side: u32, format: Format) -> Option<String> {
    let bytes = read(source).ok()?;
    shrink(&bytes, side, format).ok().map(|bytes| crate::news::base64(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    #[test]
    fn pictures_shrink_and_keep_their_shape() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).unwrap() };
        let mut source = Vec::new();
        let mut encoder = png::Encoder::new(&mut source, 400, 200);
        encoder.set_color(png::ColorType::Rgba);
        encoder.write_header().unwrap().write_image_data(&[90; 400 * 200 * 4]).unwrap();
        let small = shrink(&source, 100, Format::Png).unwrap();
        let about = png::Decoder::new(std::io::Cursor::new(&small)).read_info().unwrap();
        assert_eq!((about.info().width, about.info().height), (100, 50));
        assert!(shrink(&source, 100, Format::Jpeg).unwrap().starts_with(&[0xff, 0xd8]));
        assert!(shrink(b"not a picture", 100, Format::Jpeg).is_err());
    }
}
