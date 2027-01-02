import { Mark } from '@/components/mark';
import { sections } from '@/lib/sections';
import { source } from '@/lib/source';
import { DocsLayout } from 'fumadocs-ui/layouts/notebook';

export default function Layout({ children }: LayoutProps<'/'>) {
  return (
    <DocsLayout
      tree={source.getPageTree()}
      nav={{ title: <><Mark /> CortexKit Docs</>, url: '/', mode: 'top' }}
      tabMode="navbar"
      // The home page isn't in the sidebar, so the first tab opens the same page under its own address, which is.
      tabs={sections().map(({ name, urls }) => ({ title: name, url: urls.find((url) => url !== '/')!, urls: new Set(urls) }))}
      sidebar={{ collapsible: false }}
      themeSwitch={{ mode: 'light-dark-system' }}
    >
      {children}
    </DocsLayout>
  );
}
