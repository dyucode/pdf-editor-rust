#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditCapability {
    NativeEditable,
    NativeEditableWithSubstitution,
    ScanEditable,
    ManualRegionOnly,
    ViewOnly,
}

impl EditCapability {
    pub fn is_directly_editable(&self) -> bool {
        matches!(
            self,
            Self::NativeEditable | Self::NativeEditableWithSubstitution | Self::ScanEditable
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEngineKind {
    NativeVector,
    ScannedImage,
}
