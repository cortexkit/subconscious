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
      tabs={sections().map(({ name, urls }) => ({ title: name, url: urls[0], urls: new Set(urls) }))}
      sidebar={{ collapsible: false }}
      themeSwitch={{ mode: 'light-dark-system' }}
    >
      {children}
    </DocsLayout>
  );
}
