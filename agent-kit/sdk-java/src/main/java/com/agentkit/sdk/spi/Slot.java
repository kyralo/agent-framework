package com.agentkit.sdk.spi;

import java.lang.annotation.ElementType;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.lang.annotation.Target;

/**
 * 标注一个抽象接口对应骨架哪个槽位。
 *
 * <p>{@code name} 与 manifest.json 中的模块名一致；{@code mode} 是该槽位的扩展语义；
 * {@code wired} 表示消息管线是否已接通——未接通的接口只是契约，{@link com.agentkit.sdk.runtime.PluginRuntime}
 * 暂不能注册它。
 */
@Retention(RetentionPolicy.RUNTIME)
@Target(ElementType.TYPE)
public @interface Slot {
    String name();

    Mode mode();

    boolean wired() default false;

    enum Mode {
        REPLACE("replace"), ADD("add"), INTERCEPT("intercept");

        private final String wire;

        Mode(String wire) {
            this.wire = wire;
        }

        public String wire() {
            return wire;
        }
    }
}
