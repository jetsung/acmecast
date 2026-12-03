import type { CSSProperties } from "react";
import { Typography } from "antd";

/** 页脚链接入口：登录页与后台正文页脚共用，避免两处硬编码漂移。 */
const FOOTER_LINKS = [
  { label: "Documents", href: "https://acmecast.gcli.cn/" },
  { label: "GitHub", href: "https://github.com/jetsung/acmecast" },
  { label: "AtomGit", href: "https://atomgit.com/jetsung/acmecast" },
] as const;

/** 页脚：版权信息 + 文档站 / GitHub / AtomGit 链接。 */
export function RepoFooter({ style }: { style?: CSSProperties }) {
  return (
    <div
      style={{
        marginTop: 28,
        paddingTop: 16,
        borderTop: "1px solid #edf0f7",
        textAlign: "center",
        ...style,
      }}
    >
      <Typography.Text type="secondary" style={{ fontSize: 12 }}>
        © {new Date().getFullYear()} AcmeCast ·{" "}
        {FOOTER_LINKS.map((link, index) => (
          <span key={link.href}>
            {index > 0 && " · "}
            <a
              href={link.href}
              target="_blank"
              rel="noopener noreferrer"
              style={{ color: "inherit" }}
            >
              {link.label}
            </a>
          </span>
        ))}
      </Typography.Text>
    </div>
  );
}
