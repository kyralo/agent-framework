package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import java.util.List;

public record Checkpoint(@JsonProperty("session_id") String sessionId, int step, List<Message> messages) {}
