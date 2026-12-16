use super::*;

/// Some agents (Claude Code) flatten mentions into plain text before
/// storing a prompt, so a replayed user message arrives as `[@name](uri)` links
/// followed by `<context ref="uri">…</context>` sections. Turn those back into
/// mention blocks so a resumed thread shows chips instead of the raw payload.
pub(super) fn restore(
    message: Vec<acp_v2::ContentBlock>,
    path_style: PathStyle,
) -> Vec<acp_v2::ContentBlock> {
    let mut restored = Vec::with_capacity(message.len());
    let mut pending_text = String::new();
    for block in message {
        match block {
            acp_v2::ContentBlock::Text(text_content) => pending_text.push_str(&text_content.text),
            block => {
                restore_mentions_in_text(
                    std::mem::take(&mut pending_text),
                    path_style,
                    &mut restored,
                );
                restored.push(block);
            }
        }
    }
    restore_mentions_in_text(pending_text, path_style, &mut restored);
    restored
}

const CONTEXT_OPEN: &str = "<context ref=\"";
const CONTEXT_CLOSE: &str = "</context>";

fn restore_mentions_in_text(
    text: String,
    path_style: PathStyle,
    blocks: &mut Vec<acp_v2::ContentBlock>,
) {
    if text.is_empty() {
        return;
    }
    if !text.contains("[@") {
        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text)));
        return;
    }

    let mut contexts: collections::HashMap<String, String> = Default::default();
    let mut remaining = text.as_str();
    let mut prose = String::new();
    while let Some(open) = remaining.find(CONTEXT_OPEN) {
        let after_open = &remaining[open + CONTEXT_OPEN.len()..];
        let Some(uri_end) = after_open.find("\">") else {
            break;
        };
        let uri = &after_open[..uri_end];
        let body_and_rest = &after_open[uri_end + 2..];
        let Some(close) = body_and_rest.find(CONTEXT_CLOSE) else {
            break;
        };
        if MentionUri::parse(uri, path_style).is_err() {
            break;
        }
        let body = &body_and_rest[..close];
        let body = body.strip_prefix('\n').unwrap_or(body);
        let body = body.strip_suffix('\n').unwrap_or(body);
        contexts.insert(uri.to_string(), body.to_string());
        let before = &remaining[..open];
        prose.push_str(before.strip_suffix('\n').unwrap_or(before));
        remaining = &body_and_rest[close + CONTEXT_CLOSE.len()..];
    }
    prose.push_str(remaining);

    let mut segment_start = 0;
    for (range, mention_uri) in parse_mention_links(&prose, path_style) {
        if segment_start < range.start {
            blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                prose[segment_start..range.start].to_string(),
            )));
        }
        let uri = mention_uri.to_uri().to_string();
        let content = contexts
            .iter()
            .find(|(context_uri, _)| {
                MentionUri::parse(context_uri, path_style).ok().as_ref() == Some(&mention_uri)
            })
            .map(|(context_uri, _)| context_uri.clone())
            .and_then(|context_uri| contexts.remove(&context_uri));
        blocks.push(match content {
            Some(content) => acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                acp_v2::EmbeddedResourceResource::TextResourceContents(
                    acp_v2::TextResourceContents::new(content, uri),
                ),
            )),
            None => acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new(
                mention_uri.name(),
                uri,
            )),
        });
        segment_start = range.end;
    }
    if segment_start < prose.len() {
        blocks.push(acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            prose[segment_start..].to_string(),
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_restore_flattened_mentions() {
        let uri = "zed:///agent/thread/abc-123?name=Dad+joke+request";
        let replayed = format!(
            "[@abc-123?name=Dad+joke+request]({uri}) and this one?\n<context ref=\"{uri}\">\n# Earlier thread\n\nhello\n</context>"
        );
        let blocks = super::restore(
            vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                replayed,
            ))],
            PathStyle::local(),
        );

        assert_eq!(blocks.len(), 2, "{blocks:?}");
        let acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
            resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
            ..
        }) = &blocks[0]
        else {
            panic!("expected an embedded mention, got {:?}", blocks[0]);
        };
        assert_eq!(resource.text, "# Earlier thread\n\nhello");
        assert!(matches!(
            MentionUri::parse(&resource.uri, PathStyle::local()),
            Ok(MentionUri::Thread { name, .. }) if name == "Dad joke request"
        ));
        let acp_v2::ContentBlock::Text(text) = &blocks[1] else {
            panic!("expected text, got {:?}", blocks[1]);
        };
        assert_eq!(text.text, " and this one?");
    }

    #[test]
    fn test_restore_flattened_mentions_leaves_plain_text() {
        let blocks = super::restore(
            vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "no mentions <context> here".to_string(),
            ))],
            PathStyle::local(),
        );
        assert!(matches!(
            blocks.as_slice(),
            [acp_v2::ContentBlock::Text(text)] if text.text == "no mentions <context> here"
        ));
    }
}
