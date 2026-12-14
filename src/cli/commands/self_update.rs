use self_update::cargo_crate_version;
use self_update::errors::Error;
use self_update::update::UpdateStrategy;

pub fn update_rv() -> anyhow::Result<()> {
    let result = self_update::backends::github::Update::configure()
        .repo_owner("a2-ai")
        .repo_name("rv")
        .bin_name("rv")
        .show_download_progress(true)
        .check_install_path_writable(true)
        .current_version(cargo_crate_version!())
        // while rv is < 1.0
        .update_strategy(UpdateStrategy::Latest)
        .build()
        .and_then(|updater| updater.update());

    let status = match result {
        Ok(status) => status,
        Err(Error::InstallPathNotWritable { path, .. }) => {
            anyhow::bail!(
                "rv cannot update itself because you don't have permission to write to {}.\n\
                 If an administrator installed rv for all users, ask them to update it, \
                 or rerun `rv self update` with elevated privileges.",
                path.display()
            );
        }
        Err(e) => return Err(e.into()),
    };

    if status.is_up_to_date() {
        println!("rv is already up to date");
        return Ok(());
    }

    println!("rv updated to {}", status.version());
    Ok(())
}
