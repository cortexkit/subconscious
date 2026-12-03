import { source } from '@/lib/source';
import { DocsLayout } from 'fumadocs-ui/layouts/docs';

export default function Layout({ children }: LayoutProps<'/'>) {
  return (
    <DocsLayout
      tree={source.getPageTree()}
      nav={{ title: 'CortexKit', url: '/' }}
      themeSwitch={{ enabled: false }}
    >
      {children}
    </DocsLayout>
  );
}
