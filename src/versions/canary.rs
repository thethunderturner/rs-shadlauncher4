use super::{SHADPS4_CANARY, github_client, github_runtime, install};
use octocrab::{Octocrab, models::repos::Release};
use std::time::Duration;

pub struct Comparison {
    pub installed: Option<String>,
    pub latest: String,
}

impl Comparison {
    pub fn update_available(&self) -> bool {
        self.installed.as_deref().and_then(build_number) < build_number(&self.latest)
    }

    pub fn release_url(&self) -> String {
        let repo = SHADPS4_CANARY;
        format!("https://github.com/{}/{}/releases/tag/{}", repo.owner, repo.name, self.latest)
    }
}

pub fn check(installed: Option<String>) -> Result<Comparison, String> {
    let latest = github_runtime()?.block_on(async {
        let client = github_client()?;
        tokio::time::timeout(Duration::from_secs(30), latest_release(&client))
            .await
            .map_err(|_| "Checking for Canary updates timed out. Try again.".to_owned())?
    })?;
    Ok(Comparison {
        installed,
        latest: latest.tag_name,
    })
}

pub fn installed_codename(tag: &str) -> Option<String> {
    build_number(tag)?;
    github_runtime().ok()?.block_on(async {
        let client = github_client().ok()?;
        let release = tokio::time::timeout(
            Duration::from_secs(30),
            install::tagged_release(&client, SHADPS4_CANARY, tag),
        )
        .await
        .ok()?
        .ok()?;
        let asset = install::platform_asset(&release.assets).ok()?;
        archive_commit(&asset.name).map(str::to_owned)
    })
}

pub(super) fn archive_commit(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    let (_, commit) = stem.rsplit_once('-')?;
    (extension.eq_ignore_ascii_case("zip")
        && (7..=40).contains(&commit.len())
        && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(commit)
}

pub fn build_number(tag: &str) -> Option<u64> {
    let number = tag.strip_prefix("canary-")?;
    if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
        number.parse().ok()
    } else {
        None
    }
}

pub async fn latest_release(client: &Octocrab) -> Result<Release, String> {
    let mut page = client
        .repos(SHADPS4_CANARY.owner, SHADPS4_CANARY.name)
        .releases()
        .list()
        .send()
        .await
        .map_err(|error| format!("Could not fetch shadPS4 Canary releases: {error}"))?;
    loop {
        if let Some(release) = page
            .take_items()
            .into_iter()
            .find(|release| !release.draft && build_number(&release.tag_name).is_some())
        {
            return Ok(release);
        }
        page = client
            .get_page(&page.next)
            .await
            .map_err(|error| format!("Could not fetch shadPS4 Canary releases: {error}"))?
            .ok_or("GitHub has no published shadPS4 Canary builds.")?;
    }
}

#[cfg(test)]
mod tests {
    use super::archive_commit;

    #[test]
    fn reads_canary_commit_from_archive_filename() {
        for platform in ["linux-sdl", "ubuntu64", "win64-sdl", "macos-sdl"] {
            let name = format!("shadps4-{platform}-2026-12-09-643f752.zip");
            assert_eq!(archive_commit(&name), Some("643f752"));
        }
        assert_eq!(archive_commit("shadps4-linux-sdl-2026-12-09.zip"), None);
        assert_eq!(archive_commit("shadps4-linux-sdl-2026-12-09-canary31.zip"), None);
    }
}
