// Icon + UAC manifest (BIOS WMI needs admin).
fn main() {
    winresource::WindowsResource::new()
        .set_icon("omen.ico")
        .set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
<requestedExecutionLevel level="requireAdministrator" uiAccess="false"/>
</requestedPrivileges></security></trustInfo></assembly>"#,
        )
        .compile()
        .unwrap();
}
