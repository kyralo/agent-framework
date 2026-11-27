package com.agentkit.sdk.model;

/**
 * 多模态/推理内容块。字段按 type 取用；Jackson 全局 NON_NULL 会省略未用字段。
 */
public record ContentPart(
        String type,
        String text,
        String mime,
        String data,
        String detail,
        String name,
        String signature) {

    public static ContentPart text(String text) {
        return new ContentPart("text", text, null, null, null, null, null);
    }

    public static ContentPart image(String mime, String data, String detail) {
        return new ContentPart("image", null, mime, data, detail, null, null);
    }

    public static ContentPart document(String mime, String data, String name) {
        return new ContentPart("document", null, mime, data, null, name, null);
    }

    public static ContentPart audio(String mime, String data) {
        return new ContentPart("audio", null, mime, data, null, null, null);
    }

    public static ContentPart reasoning(String text, String signature) {
        return new ContentPart("reasoning", text, null, null, null, null, signature);
    }
}
