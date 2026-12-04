use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Bundled icons shared by the directory listing and sidebar.
pub struct Icons {
    folder: Image,
    file: Image,
    trash: Image,
    home: Image,
    drive: Image,
}

impl Icons {
    pub fn new() -> Self {
        Self {
            folder: load_builtin(include_bytes!("../ui/icons/folder.svg")),
            file: load_builtin(include_bytes!("../ui/icons/file.svg")),
            trash: load_builtin(include_bytes!("../ui/icons/trash.svg")),
            home: load_builtin(include_bytes!("../ui/icons/home.svg")),
            drive: load_builtin(include_bytes!("../ui/icons/drive.svg")),
        }
    }

    pub fn folder(&self) -> Image {
        self.folder.clone()
    }

    pub fn trash(&self) -> Image {
        self.trash.clone()
    }

    pub fn home(&self) -> Image {
        self.home.clone()
    }

    pub fn drive(&self) -> Image {
        self.drive.clone()
    }

    pub fn file(&self) -> Image {
        self.file.clone()
    }
}

fn load_builtin(bytes: &'static [u8]) -> Image {
    // Bundled SVGs: write to a temp-memory buffer Slint can parse. Simplest path:
    // decode at runtime via `slint::Image::load_from_svg_data`.
    Image::load_from_svg_data(bytes).unwrap_or_else(|_| {
        // Fallback: empty 1x1 image.
        let buf = SharedPixelBuffer::<Rgba8Pixel>::new(1, 1);
        Image::from_rgba8(buf)
    })
}
