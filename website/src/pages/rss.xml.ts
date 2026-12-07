import type { APIRoute } from "astro";
import { buildRssXml, loadBlogPosts } from "../marketing/data/blog.mjs";

export const GET: APIRoute = () => {
  const xml = buildRssXml(loadBlogPosts());
  return new Response(xml, {
    headers: { "Content-Type": "application/xml; charset=utf-8" },
  });
};
