package com.example.opsagent;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;

/** 极简 JSON 构建:obj("k", v, ...) 按序写入 Integer/Boolean/String/ObjectNode。 */
public final class Json {
    private static final ObjectMapper M = new ObjectMapper();

    private Json() {}

    public static ObjectNode obj(Object... kv) {
        ObjectNode n = M.createObjectNode();
        for (int i = 0; i + 1 < kv.length; i += 2) {
            String k = (String) kv[i];
            Object v = kv[i + 1];
            if (v instanceof Integer) n.put(k, (Integer) v);
            else if (v instanceof Boolean) n.put(k, (Boolean) v);
            else if (v instanceof String) n.put(k, (String) v);
            else if (v instanceof ObjectNode) n.set(k, (ObjectNode) v);
        }
        return n;
    }

    public static String toJson(Object o) {
        return M.valueToTree(o).toString();
    }
}
