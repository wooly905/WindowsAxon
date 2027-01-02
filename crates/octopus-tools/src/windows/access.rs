use super::{
    execution::{checked, ps_script},
    undo::Journal,
};
use crate::{DANGER, ToolResult, ToolSet, error, files::writable};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const ACL: &str = r"
    $item = Get-Item -LiteralPath $p.path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Reparse points are not supported.' }
    $section = [Security.AccessControl.AccessControlSections]::Access
    $acl = $item.GetAccessControl($section)
";

#[derive(Deserialize, JsonSchema)]
struct Args {
    path: PathBuf,
    principal: String,
    rights: String,
    #[serde(default)]
    inherit: bool,
    #[serde(default)]
    remove: bool,
}

pub(super) fn register(set: &mut ToolSet, journal: Journal, skills: Option<PathBuf>) {
    set.sync("acl_set", "Add or remove one explicit Allow rule. Preserves ownership and inheritance. Supports undo.", DANGER,
        move |args: Args| change(args, &journal, skills.as_deref()));
}

fn compare(path: &Path) -> String {
    let path = path.to_string_lossy();
    path.strip_prefix(r"\\?\")
        .unwrap_or(&path)
        .trim_end_matches('\\')
        .to_lowercase()
}

fn validate(path: &Path, skills: Option<&Path>) -> Result<PathBuf, String> {
    let path = writable(path, skills)?;
    let key = compare(&path);
    let resolved = compare(&std::fs::canonicalize(&path).map_err(error)?);
    let within = |base: &str| {
        key == base
            || key
                .strip_prefix(base)
                .is_some_and(|tail| tail.starts_with('\\'))
    };
    if key != resolved || path.parent().is_none() || key.starts_with(r"\\") {
        return Err(
            "Permissions cannot be changed on a root, remote path, or reparse target.".into(),
        );
    }
    for root in [
        "WINDIR",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ] {
        if std::env::var_os(root).is_some_and(|root| within(&compare(Path::new(&root)))) {
            return Err("Permissions cannot be changed on protected folders.".into());
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let home = PathBuf::from(home);
        if home.parent().is_some_and(|parent| within(&compare(parent))) && !within(&compare(&home))
        {
            return Err("Permissions cannot be changed on other users' profiles.".into());
        }
    }
    Ok(path)
}

fn run(args: Value, body: &str) -> ToolResult {
    let command = ps_script(&format!("{ACL}\n{body}"), args)?;
    let handle = tokio::runtime::Handle::try_current().map_err(error)?;
    handle
        .block_on(checked(command, Duration::from_secs(20)))
        .map(|text| text.trim().into())
}

fn change(args: Args, journal: &Journal, skills: Option<&Path>) -> ToolResult {
    if !matches!(
        args.rights.as_str(),
        "Read" | "ReadAndExecute" | "Modify" | "FullControl"
    ) {
        return Err("Unsupported rights.".into());
    }
    if args.principal.trim().is_empty() || args.principal.contains('\0') {
        return Err("Enter an account or group name.".into());
    }
    let path = validate(&args.path, skills)?;
    let path = path.to_str().ok_or("The path must be valid Unicode.")?;
    journal.transaction(|writer| {
        let previous = current(path)?;
        let next = run(json!({"path": path, "principal": args.principal, "rights": args.rights,
            "inherit": args.inherit, "remove": args.remove}), r"
            $inheritance = [Security.AccessControl.InheritanceFlags]::None
            if ($p.inherit -and $item.PSIsContainer) { $inheritance = [Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit' }
            $rule = [Security.AccessControl.FileSystemAccessRule]::new($p.principal,
                [Security.AccessControl.FileSystemRights]$p.rights, $inheritance,
                [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow)
            if ($p.remove) { $acl.RemoveAccessRuleSpecific($rule) } else { $acl.AddAccessRule($rule) }
            $item.SetAccessControl($acl)
            $item.GetAccessControl($section).GetSecurityDescriptorSddlForm($section)
        ")?;
        writer.record("acl", "acl_set", path, Some(previous.clone()), Some(next)).inspect_err(|_| {
            let _ = restore(path, Some(&previous));
        })?;
        Ok("Access rule updated. Undo is available.".into())
    })
}

pub(super) fn current(path: &str) -> ToolResult {
    validate(Path::new(path), None)?;
    run(
        json!({"path": path}),
        "$acl.GetSecurityDescriptorSddlForm($section)",
    )
}

pub(super) fn restore(path: &str, value: Option<&str>) -> Result<(), String> {
    let data = validate(Path::new(path), None)?;
    run(
        json!({"path": data, "sddl": value.ok_or("Missing access-rule snapshot.")?}),
        r"
        $acl.SetSecurityDescriptorSddlForm($p.sddl, $section)
        $item.SetAccessControl($acl)
    ",
    )?;
    Ok(())
}
