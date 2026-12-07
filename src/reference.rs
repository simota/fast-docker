use anyhow::{bail, Result};

pub const DEFAULT_REGISTRY: &str = "docker.io";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl Reference {
    pub fn parse(input: &str) -> Result<Reference> {
        if input.is_empty() || input.chars().any(|c| c.is_whitespace()) {
            bail!("invalid reference format: {:?}", input);
        }
        let (name, digest) = match input.split_once('@') {
            Some((n, d)) => (n, Some(d.to_string())),
            None => (input, None),
        };
        let last_slash = name.rfind('/').map(|i| i + 1).unwrap_or(0);
        let (name, tag) = match name[last_slash..].rfind(':') {
            Some(i) => (&name[..last_slash + i], Some(name[last_slash + i + 1..].to_string())),
            None => (name, None),
        };
        let (registry, repository) = match name.split_once('/') {
            Some((first, rest))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                (first.to_string(), rest.to_string())
            }
            _ => (DEFAULT_REGISTRY.to_string(), name.to_string()),
        };
        let registry = if registry == "index.docker.io" || registry == "registry-1.docker.io" {
            DEFAULT_REGISTRY.to_string()
        } else {
            registry
        };
        let repository = if registry == DEFAULT_REGISTRY && !repository.contains('/') {
            format!("library/{}", repository)
        } else {
            repository
        };
        if repository.chars().any(|c| c.is_ascii_uppercase()) {
            bail!("invalid reference format: repository name must be lowercase");
        }
        if repository.is_empty() {
            bail!("invalid reference format: {:?}", input);
        }
        let tag = if tag.is_none() && digest.is_none() {
            Some("latest".to_string())
        } else {
            tag
        };
        Ok(Reference { registry, repository, tag, digest })
    }

    pub fn api_host(&self) -> &str {
        if self.registry == DEFAULT_REGISTRY {
            "registry-1.docker.io"
        } else {
            &self.registry
        }
    }

    pub fn familiar_name(&self) -> String {
        if self.registry == DEFAULT_REGISTRY {
            self.repository
                .strip_prefix("library/")
                .unwrap_or(&self.repository)
                .to_string()
        } else {
            format!("{}/{}", self.registry, self.repository)
        }
    }

    pub fn full_name(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }

    pub fn manifest_ref(&self) -> String {
        self.digest
            .clone()
            .or_else(|| self.tag.clone())
            .unwrap_or_else(|| "latest".into())
    }

    pub fn familiar_string(&self) -> String {
        let mut s = self.familiar_name();
        if let Some(t) = &self.tag {
            s.push(':');
            s.push_str(t);
        }
        if let Some(d) = &self.digest {
            s.push('@');
            s.push_str(d);
        }
        s
    }

    pub fn full_string(&self) -> String {
        let mut s = self.full_name();
        if let Some(t) = &self.tag {
            s.push(':');
            s.push_str(t);
        }
        if let Some(d) = &self.digest {
            s.push('@');
            s.push_str(d);
        }
        s
    }

    pub fn tagged_key(&self) -> Option<String> {
        self.tag.as_ref().map(|t| format!("{}:{}", self.familiar_name(), t))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_variants() {
        let r = Reference::parse("alpine").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag.as_deref(), Some("latest"));
        assert_eq!(r.familiar_string(), "alpine:latest");
        assert_eq!(r.full_string(), "docker.io/library/alpine:latest");

        let r = Reference::parse("localhost:5000/foo/bar:1.0").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "foo/bar");
        assert_eq!(r.tag.as_deref(), Some("1.0"));
        assert_eq!(r.familiar_string(), "localhost:5000/foo/bar:1.0");

        let r = Reference::parse("ghcr.io/a/b@sha256:abc").unwrap();
        assert_eq!(r.tag, None);
        assert_eq!(r.digest.as_deref(), Some("sha256:abc"));

        let r = Reference::parse("user/img:v2").unwrap();
        assert_eq!(r.repository, "user/img");
        assert_eq!(r.familiar_string(), "user/img:v2");

        let r = Reference::parse("docker.io/library/nginx:1.25").unwrap();
        assert_eq!(r.familiar_string(), "nginx:1.25");

        assert!(Reference::parse("Alpine").is_err());
    }
}
