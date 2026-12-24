import finlandica from "@fontsource/finlandica-text/files/finlandica-text-latin-500-normal.woff2?inline";
import jersey from "@fontsource/jersey-10/files/jersey-10-latin-400-normal.woff2?inline";
import { ImageResponse } from "takumi-js/response";
import relay from "../../public/relay.png?inline";
import { appName, docsRoute } from "./shared";

const fonts = [
  { name: "Jersey 10", data: Buffer.from(jersey.split(",")[1], "base64") },
  {
    name: "Finlandica Text",
    data: Buffer.from(finlandica.split(",")[1], "base64"),
    weight: 500,
  },
];

export function pageImage(title: string, url: string) {
  const path = url === docsRoute ? `${url}/` : url;
  const folder = path.slice(1, path.lastIndexOf("/") + 1);
  return new ImageResponse(
    <div
      style={{
        width: "100%",
        height: "100%",
        backgroundColor: "#121618",
        color: "#e3edef",
        fontFamily: '"Jersey 10"',
        fontSize: title.length > 23 ? 100 : 128,
        lineHeight: 0.95,
        textWrap: "balance",
        padding: 80,
        display: "flex",
        flexDirection: "column",
      }}
    >
      <div
        style={{
          position: "absolute",
          bottom: 0,
          left: 0,
          width: 1200,
          height: 400,
          backgroundColor: "hsl(172, 66%, 50%)",
          backgroundImage: `url(${relay})`,
          backgroundSize: "100% 100%",
          backgroundBlendMode: "multiply",
          mixBlendMode: "screen",
          opacity: 0.2,
          transform: "scaleX(-1)",
        }}
      />
      <div
        style={{
          fontFamily: '"Finlandica Text"',
          fontWeight: 500,
          fontSize: 36,
          color: "hsl(172, 66%, 50%)",
          marginBottom: 4,
        }}
      >
        {folder}
      </div>
      <div>{title}</div>
      <div style={{ position: "absolute", left: 80, bottom: 54, fontSize: 76 }}>
        {appName}
      </div>
    </div>,
    {
      width: 1200,
      height: 630,
      fonts,
    },
  );
}
