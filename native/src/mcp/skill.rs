use std::sync::LazyLock;

use rmcp::ErrorData;
use rmcp::model::{
    Annotations, CacheScope, GetSkillResult, ListResourcesResult, ListSkillsResult, ReadResourceResult, Resource, ResourceContents, Role, Skill, SkillFrontmatter,
    SkillResource, SkillResources,
};

const TTL_MS: u64 = 3_600_000;
const MARKDOWN: &str = "text/markdown";
const SKILL_NAME: &str = "develop";

/// One file of the `develop` skill, compiled into the app and served at `uri`.
struct File {
    topic: &'static str,
    path: &'static str,
    uri: &'static str,
    description: &'static str,
    text: &'static str,
}

macro_rules! skill_file {
    ($topic:literal, $path:literal, $description:literal) => {
        File {
            topic: $topic,
            path: $path,
            uri: concat!("skill://filmlab/develop/", $path),
            description: $description,
            text: include_str!(concat!("skill/", $path)),
        }
    };
}

const FILES: &[File] = &[
    skill_file!("workflow", "SKILL.md", "How to develop photos in Filmlab: the workflow, its rules and a map of the references."),
    skill_file!("film", "references/film.md", "Physical darkroom and FilmVision LUT film: stocks, output, print controls, gauge."),
    skill_file!("curves", "references/curves.md", "The tone curve: editing points, presets, recipes and reading its numbers."),
    skill_file!("masks", "references/masks.md", "Masks for people, skin, skies and depth: inspect, try, then commit."),
    skill_file!("crop", "references/crop.md", "Crop, aspect and straightening commands."),
    skill_file!("metrics", "references/metrics.md", "What every number in an edit's answer and in each scope means."),
    skill_file!("batch", "references/batch.md", "Many photos: paste and match, culling, profiles, export."),
];

const ENTRY: &File = &FILES[0];

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---\n")?;
    Some((&rest[..end], &rest[end + "\n---\n".len()..]))
}

fn frontmatter_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let (yaml, _) = split_frontmatter(text)?;
    yaml.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(':')).map(str::trim).filter(|value| !value.is_empty())
}

/// A Markdown file's text after its YAML frontmatter, or all of it when it has none.
pub fn body_without_frontmatter(text: &str) -> &str {
    split_frontmatter(text).map_or(text, |(_, body)| body.trim_start_matches('\n'))
}

struct Catalog {
    skill: Skill,
    resources: Vec<Resource>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    let name = frontmatter_field(ENTRY.text, "name").unwrap_or(SKILL_NAME);
    let description = frontmatter_field(ENTRY.text, "description").unwrap_or_default();
    let files = FILES.iter().map(|f| SkillResource::from_bytes(f.uri, f.text.as_bytes())).collect();
    let skill = Skill::new(ENTRY.uri, SkillFrontmatter::new(name, description), SkillResources::Files(files));
    let resources = FILES
        .iter()
        .map(|f| {
            Resource::new(f.uri, format!("{SKILL_NAME}/{}", f.path))
                .with_description(f.description)
                .with_mime_type(MARKDOWN)
                .with_size(f.text.len() as u64)
                .with_annotations(Annotations::default().with_audience(vec![Role::Assistant]))
        })
        .collect();
    Catalog { skill, resources }
});

pub fn list_skills() -> ListSkillsResult {
    ListSkillsResult::with_all_items(vec![CATALOG.skill.clone()]).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public)
}

pub fn get_skill(uri: &str) -> Result<GetSkillResult, ErrorData> {
    if uri != CATALOG.skill.uri {
        return Err(ErrorData::invalid_params(format!("no skill at {uri}; Filmlab serves {}", CATALOG.skill.uri), None));
    }
    Ok(GetSkillResult::new(CATALOG.skill.clone()).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public))
}

pub fn list_resources() -> ListResourcesResult {
    ListResourcesResult::with_all_items(CATALOG.resources.clone()).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public)
}

pub fn read_resource(uri: &str) -> Result<ReadResourceResult, ErrorData> {
    let file = FILES.iter().find(|f| f.uri == uri).ok_or_else(|| ErrorData::resource_not_found(format!("no resource {uri}; resources/list names them"), None))?;
    let contents = ResourceContents::text(file.text, file.uri).with_mime_type(MARKDOWN);
    Ok(ReadResourceResult::new(vec![contents]).with_ttl_ms(TTL_MS).with_cache_scope(CacheScope::Public))
}

/// The text `guide` gives for a fixed topic: the workflow without its frontmatter, or a reference file as served.
pub fn topic_text(topic: &str) -> Option<&'static str> {
    let file = FILES.iter().find(|f| f.topic == topic)?;
    Some(if file.path == ENTRY.path { body_without_frontmatter(file.text) } else { file.text })
}

/// Topics `topic_text` answers, in the skill's order.
pub fn topics() -> impl Iterator<Item = &'static str> {
    FILES.iter().map(|f| f.topic)
}

#[cfg(test)]
mod tests {
    use rmcp::model::is_sha256_digest;

    use super::*;

    #[test]
    fn the_skill_is_valid() {
        assert_eq!(CATALOG.skill.validate(), Ok(()));
        assert_eq!(list_skills().skills.len(), 1);
        assert!(get_skill(ENTRY.uri).is_ok());
        assert!(get_skill("skill://filmlab/other/SKILL.md").is_err());
    }

    #[test]
    fn frontmatter_names_the_skill() {
        assert_eq!(CATALOG.skill.frontmatter.name, SKILL_NAME);
        assert!(!CATALOG.skill.frontmatter.description.is_empty());
        assert_eq!(frontmatter_field(ENTRY.text, "description"), Some(CATALOG.skill.frontmatter.description.as_str()));
    }

    #[test]
    fn every_link_in_the_skill_is_served() {
        let links: Vec<&str> = ENTRY.text.split("](").skip(1).filter_map(|rest| rest.split_once(')')).map(|(link, _)| link).collect();
        assert_eq!(links.len(), FILES.len() - 1);
        for link in links {
            assert!(FILES.iter().any(|f| f.path == link), "SKILL.md links {link}, which the skill doesn't serve");
        }
    }

    #[test]
    fn manifest_digests_match_the_files() {
        let SkillResources::Files(files) = &CATALOG.skill.resources else { panic!("the develop skill lists its files") };
        assert_eq!(files.len(), FILES.len());
        for (entry, file) in files.iter().zip(FILES) {
            assert!(is_sha256_digest(&entry.digest), "{} has digest {}", entry.uri, entry.digest);
            assert_eq!(entry.size, file.text.len() as u64);
            assert_eq!(entry.verify(file.text.as_bytes()), Ok(()));
        }
    }

    #[test]
    fn resources_serve_every_file() {
        assert_eq!(list_resources().resources.len(), FILES.len());
        for file in FILES {
            let read = read_resource(file.uri).expect("every listed file reads");
            assert!(matches!(&read.contents[..], [ResourceContents::TextResourceContents { text, .. }] if text == file.text));
        }
        assert!(read_resource("skill://filmlab/develop/nope.md").is_err());
    }

    #[test]
    fn the_workflow_stays_short_and_bare() {
        assert!(ENTRY.text.len() <= 3200, "SKILL.md is {} bytes", ENTRY.text.len());
        let workflow = topic_text("workflow").expect("workflow topic");
        assert!(workflow.starts_with("# "));
        assert!(!workflow.contains("description:"));
        for topic in topics().skip(1) {
            assert_eq!(topic_text(topic).map(str::len), FILES.iter().find(|f| f.topic == topic).map(|f| f.text.len()));
        }
        assert_eq!(topic_text("controls"), None);
    }
}
